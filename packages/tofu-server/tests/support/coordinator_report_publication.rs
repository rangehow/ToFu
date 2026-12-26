//! The resident Coordinator must publish through the same authority the browser reads.
#![cfg(target_os = "linux")]
use super::checkpoint_continue::{wait_for_resident_attempt, wait_for_resident_ready};
use super::knowledge_batch_upload::json_response;
use super::manual_compaction_sql::Sidecar;
use super::swarm_dispatch::{connect, connect_authority, launch_server, read_request, send, MODEL};
use super::*;
use tofu_storage_client::StorageV2Client;

const CONVERSATION: &str = "coordinator-native-report-publication";
const TITLE: &str = "Verified project checkpoint";
const MESSAGE: &str = "The staged prototype passed the scoped verification.";
const CALL: &str = "publish-report-fixture";
const FINDINGS: &str = "# Validated project findings\n";
const DECISION: &str = "%PDF-1.4\n";
const SUMMARY: &str = "<!doctype html><title>Summary</title><p>Verified</p>\n";
const DIAGRAM: &str = "<svg xmlns=\"http://www.w3.org/2000/svg\"><title>Verified</title></svg>\n";
const BOARD_TASK: &str = "a1111111111111111111111111111111";
const ARCHIVED_TASK: &str = "b1111111111111111111111111111111";
const STALE_TASK: &str = "c1111111111111111111111111111111";

#[test]
fn sqlite_coordinator_tool_publishes_a_visible_report() {
    verify(true, ReportExercise::Text);
}

#[test]
fn tofudb_coordinator_tool_publishes_a_visible_report() {
    verify(false, ReportExercise::Text);
}

#[test]
fn sqlite_coordinator_turn_reaches_the_model() {
    verify(true, ReportExercise::Completion);
}

#[test]
fn tofudb_coordinator_turn_reaches_the_model() {
    verify(false, ReportExercise::Completion);
}

#[test]
fn sqlite_coordinator_report_links_task_titles_through_the_receipt() {
    verify(true, ReportExercise::TaskLinks);
}

#[test]
fn tofudb_coordinator_report_links_task_titles_through_the_receipt() {
    verify(false, ReportExercise::TaskLinks);
}

#[test]
fn sqlite_coordinator_report_publishes_owned_workspace_files() {
    verify(true, ReportExercise::Files);
}

#[test]
fn tofudb_coordinator_report_publishes_owned_workspace_files() {
    verify(false, ReportExercise::Files);
}

#[test]
fn sqlite_office_push_observes_native_report_publication_and_read() {
    verify(true, ReportExercise::OfficeLive);
}

#[test]
fn tofudb_office_push_observes_native_report_publication_and_read() {
    verify(false, ReportExercise::OfficeLive);
}

#[test]
fn sqlite_coordinator_commits_board_updates_and_history() {
    verify(true, ReportExercise::BoardWriter);
}

#[test]
fn tofudb_coordinator_commits_board_updates_and_history() {
    verify(false, ReportExercise::BoardWriter);
}

#[test]
fn sqlite_office_emits_a_committed_coordinator_board_update() {
    verify(true, ReportExercise::OfficeBoard);
}

#[test]
fn tofudb_office_emits_a_committed_coordinator_board_update() {
    verify(false, ReportExercise::OfficeBoard);
}

#[test]
fn sqlite_coordinator_delivers_a_due_board_commitment() {
    verify(true, ReportExercise::CommitmentDue);
}

#[test]
fn tofudb_coordinator_delivers_a_due_board_commitment() {
    verify(false, ReportExercise::CommitmentDue);
}

#[test]
fn sqlite_coordinator_recovers_a_retained_deadline_schedule() {
    verify(true, ReportExercise::RetainedDeadline);
}

#[test]
fn tofudb_coordinator_recovers_a_retained_deadline_schedule() {
    verify(false, ReportExercise::RetainedDeadline);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReportExercise {
    Completion,
    Text,
    TaskLinks,
    Files,
    OfficeLive,
    BoardWriter,
    OfficeBoard,
    CommitmentDue,
    RetainedDeadline,
}

enum BoardFixtureEvent {
    ToolReceipt(&'static str),
    ReadyToReplaceBinding(Value),
}

fn start_resident(root: &Path, address: SocketAddr, state: &Path, log: &Path) -> RunningServer {
    RunningServer {
        child: Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "checkpoint_continue::resident_child",
                "--nocapture",
            ])
            .env("TOFU_CHECKPOINT_FIXTURE", root)
            .env("TOFU_TEST_GUIDANCE_STATE", state)
            .env_remove("TOFU_CHECKPOINT_MOCK")
            .stdout(Stdio::piped())
            .stderr(std::fs::File::create(log).unwrap())
            .spawn()
            .unwrap(),
        address,
        data_dir: root.to_path_buf(),
        stderr: Arc::new(Mutex::new(String::new())),
    }
}

fn verify_retained_deadline(
    root: &Path,
    project: &str,
    connection: &Value,
    client: &StorageV2Client,
    provider: TcpListener,
    seed: impl Fn(&str, Value, &str) -> Value,
) {
    use sha2::{Digest, Sha256};
    use tofu_contracts::{
        coordinator_deadline::Job, router_report_notice::json_dumps_ascii_compact,
        utc::format_utc_iso8601,
    };
    let scope = tofu_contracts::coordinator_report::ReportScope {
        owner: 1,
        project_path: project.into(),
        coordinator_id: CONVERSATION.into(),
        binding_revision: 1,
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let due = (now / 60 * 60 - 120) * 1000;
    let board = json!({
        "namespace":"project.coordinator.progress.v1", "user_id":1,
        "key":tofu_contracts::coordinator_board::head_key(&scope, |text| format!("{:x}", Sha256::digest(text))),
    });
    let mut saved = board.clone();
    saved["expected_version"] = json!(0);
    saved["value"] = json!({
        "scope":scope,
        "board":{"summary":"Retained pilot board", "revision":8,"updatedAt":due - 1000,
            "tasks":[{"title":"Review the retained prototype","status":"pending",
                "due":format_utc_iso8601((due / 1000) as i64)}]},
        "taskKeys":[BOARD_TASK],
        "historyDelta":[],
        "commitments":[{"title":"Review the retained prototype","state":"open","dueAt":due,
            "firstDueAt":due,"slips":0,"createdAt":due - 1000}],
    });
    seed("record.put", saved, "retained-deadline-board");
    let job = Job::new(&scope, due, MODEL).unwrap();
    let candidate = |at, revision| {
        let schedule = job.schedule(at);
        let identity = json_dumps_ascii_compact(&json!([1, CONVERSATION, &schedule[5..]]));
        let hash = format!("{:x}", Sha256::digest(identity));
        let id = format!("commitment-due-{}", &hash[..24]);
        seed(
            "scheduler.task.create",
            json!({
                "task_id":id,"user_id":1,"name":"Coordinator commitment due","schedule":schedule,
                "command":json!({"projectPath":project,"coordinatorId":CONVERSATION,
                    "bindingRevision":revision}).to_string(),"target_conv_id":CONVERSATION,
                "task_type":"coordinator_commitment_due",
            }),
            &id,
        );
        id
    };
    let legacy_id = candidate(due + 60_000, 1);
    let stale_id = candidate(due, 2);
    let read = || {
        client
            .query("record.get", board.as_object(), None, None)
            .unwrap()
    };
    let task = |id: &str| {
        let request = json!({"user_id":1,"task_id":id});
        client
            .query("scheduler.task.get", request.as_object(), None, None)
            .unwrap()
    };
    let native_id = job.id(|text| format!("{:x}", Sha256::digest(text)));
    assert!(task(&native_id).is_null());
    assert!(read()["value"]["commitments"][0]["wake"].is_null());

    let api = launch_server(root, connection, true);
    let address = provider.local_addr().unwrap();
    let (notice_seen, observe_notice) = mpsc::channel();
    let responder = thread::spawn(move || {
        let (socket, _) = provider.accept().unwrap();
        socket
            .set_read_timeout(Some(HTTP_RESPONSE_TIMEOUT))
            .unwrap();
        let mut wire = BufReader::new(socket);
        let request = read_request(&mut wire);
        assert!(
            request["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|message| {
                    message["content"].as_str().is_some_and(|content| {
                        content.starts_with(tofu_contracts::coordinator_deadline::NOTICE)
                            && content.contains("Review the retained prototype")
                    })
                }),
            "{request}"
        );
        send(
            &mut wire,
            json!({"content":"The retained due commitment reached me.\n[END_TURN: done]"}),
            "stop",
        );
        notice_seen.send(()).unwrap();
        provider
    });
    let state = root.join("data/execution-service.json");
    let log = root.join("resident-retained-deadline.stderr");
    let mut resident = start_resident(root, address, &state, &log);
    wait_for_resident_ready(&mut resident, &state, &log);
    observe_notice
        .recv_timeout(FIXTURE_STARTUP_TIMEOUT)
        .unwrap_or_else(|error| {
            panic!(
                "Retained schedule {legacy_id} produced no notice: {error}\n{}",
                std::fs::read_to_string(&log).unwrap(),
            )
        });
    let provider = responder.join().unwrap();
    let completed = task(&native_id);
    assert_eq!(completed["last_result"], "started", "{completed}");
    let attempt = json!({"user_id":1,"task_id":completed["last_execution_task_id"]});
    let worker = client
        .query("worker_job.get", attempt.as_object(), None, None)
        .unwrap();
    assert_eq!(worker["payload"]["principal"]["kind"], "system", "{worker}");
    assert_eq!(
        worker["payload"]["principal"]["owner_user_id"], 1,
        "{worker}"
    );
    assert_eq!(
        worker["payload"]["principal"]["scopes"],
        json!([]),
        "{worker}"
    );
    let attempt_id = completed["last_execution_task_id"]
        .as_str()
        .unwrap()
        .strip_prefix("conversation-attempt:")
        .unwrap();
    wait_for_resident_attempt(client, attempt_id, &mut resident, &log);
    let settled = read()["value"]["commitments"][0]["wake"].clone();
    assert_eq!(settled["disposition"], "started", "{settled}");
    let encoded: String = project.bytes().map(|byte| format!("%{byte:02X}")).collect();
    let visible = json_response(
        &get(
            api.address,
            &format!("/api/v4/project/coordination/progress?path={encoded}"),
        ),
        200,
    );
    assert_eq!(
        visible["data"]["commitments"][0]["wake"], settled,
        "{visible}"
    );
    let retired = task(&legacy_id);
    assert!(
        retired["enabled"] == false || retired["enabled"] == 0,
        "{retired}"
    );
    let stale = task(&stale_id);
    assert!(stale["enabled"] == true || stale["enabled"] == 1, "{stale}");
    assert_eq!(retired["schedule"], job.schedule(due + 60_000));
    assert_eq!(completed["schedule"], retired["schedule"]);

    drop(resident);
    std::fs::remove_file(&state).unwrap();
    let mut resident = start_resident(root, address, &state, &log);
    wait_for_resident_ready(&mut resident, &state, &log);
    let witness = "Check that the Coordinator can take my next request after restarting.";
    let next_model_call = thread::spawn(move || {
        let (socket, _) = provider.accept().unwrap();
        socket
            .set_read_timeout(Some(HTTP_RESPONSE_TIMEOUT))
            .unwrap();
        let mut wire = BufReader::new(socket);
        let request = read_request(&mut wire);
        assert!(
            request["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|message| user_message_delivers(message, witness)),
            "{request}"
        );
        send(
            &mut wire,
            json!({"content":"The Coordinator is ready.\n[END_TURN: done]"}),
            "stop",
        );
        provider
    });
    let submitted = json_response(&request_with_body(
        api.address, "POST", &format!("/api/v4/conversations/{CONVERSATION}/turns"), None,
        &json!({"commandId":"retained-deadline-restart-witness", "message":witness,
            "config":{"model":MODEL,"projectPath":project,"projectPaths":[project],"readOnlyPaths":[]}}).to_string(),
    ), 200);
    let following_attempt = submitted["data"]["attempt"]["attemptId"].as_str().unwrap();
    wait_for_resident_attempt(client, following_attempt, &mut resident, &log);
    let provider = next_model_call.join().unwrap();
    assert_eq!(read()["value"]["commitments"][0]["wake"], settled);
    assert_eq!(task(&native_id), completed);
    let schedules = json!({"user_id":1,"limit":0});
    let retained_tasks = client
        .query("scheduler.task.list", schedules.as_object(), None, None)
        .unwrap();
    assert_eq!(
        retained_tasks.as_array().unwrap().len(),
        3,
        "{retained_tasks}"
    );
    provider.set_nonblocking(true).unwrap();
    assert!(
        matches!(provider.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
    );
    drop(api);
}

fn verify(sqlite: bool, exercise: ReportExercise) {
    let publish = exercise != ReportExercise::Completion;
    let task_links = exercise == ReportExercise::TaskLinks;
    let report_files = exercise == ReportExercise::Files;
    let office_board = exercise == ReportExercise::OfficeBoard;
    let office_live = exercise == ReportExercise::OfficeLive || office_board;
    let board_writer = exercise == ReportExercise::BoardWriter;
    let commitment_due = exercise == ReportExercise::CommitmentDue;
    let instruction = if board_writer || office_board || commitment_due {
        "Update the project task board."
    } else {
        "Publish the verified checkpoint."
    };
    let root = scratch("coordinator-report-publication");
    let sql = sqlite.then(|| Sidecar::start(&root));
    let native = (!sqlite).then(|| {
        if !office_live {
            return start_native_authority(&root, false);
        }
        let foreign = start_native_authority_for_owner(&root, 2, false);
        let config = json!({"host":"127.0.0.1","port":foreign.address.port(),
            "token":TOKEN,"ownerId":2,"tenantId":1});
        let other = connect_authority(&root, &config);
        super::knowledge_batch_upload::seed_other(|operation, body, id| {
            other
                .command(operation, body.as_object(), Some(id), None)
                .unwrap()
        });
        drop(other);
        drop(foreign);
        serve_native_authority_for_owner(&root, 1, false)
    });
    if let Some(sql) = sql.as_ref().filter(|_| office_live) {
        super::knowledge_batch_upload::seed_other(|op, body, id| sql.seed(op, body, id));
    }
    let (connection, client) = if let Some(sql) = &sql {
        let config = json!({"host":"127.0.0.1","port":sql.authority.port,"token":TOKEN,
            "backend":"sqlite","protocol":"storage.v1","ownerId":1});
        let client = connect_authority(&root, &config);
        (config, client)
    } else {
        connect(&root, native.as_ref().unwrap())
    };
    let project = root.join("project");
    std::fs::create_dir(&project).unwrap();
    let project = project.to_str().unwrap();
    let seed = |operation: &str, payload: Value, command: &str| {
        if let Some(sql) = &sql {
            sql.seed(operation, payload, command)
        } else {
            client
                .command(operation, payload.as_object(), Some(command), None)
                .unwrap()
        }
    };
    let mut settings = json!({"projectPath":project});
    if exercise == ReportExercise::RetainedDeadline {
        settings["model"] = json!(MODEL);
    }
    seed(
        "conversation.create",
        json!({
            "conv_id":CONVERSATION,"user_id":1,"settings":settings,
        }),
        "report-coordinator-conversation",
    );
    let binding = tofu_project::dispatch_repo_ext::seg_key(project);
    seed(
        "record.put",
        json!({
            "namespace":"project.coordination.binding.v1","key":format!("1:{binding}"),
            "user_id":1,"expected_version":0,"value":{
                "user_id":1,"projectPath":project,"conversationId":CONVERSATION,
            },
        }),
        "report-coordinator-binding",
    );

    if task_links {
        let scope = json!({
            "owner":1,"projectPath":project,"coordinatorId":CONVERSATION,"bindingRevision":1,
        });
        let board_path = serde_json::to_string(project).unwrap();
        let board_key = tofu_project::dispatch_repo_ext::seg_key(&board_path);
        seed(
            "record.put",
            json!({
                "namespace":"project.coordinator.progress.v1","key":format!("1:{board_key}"),
                "user_id":1,"expected_version":0,"value":{
                    "scope":scope,
                    "board":{"summary":"Prototype verification","revision":7,"updatedAt":5,
                        "tasks":[{"title":"Review prototype","status":"completed"}]},
                    "taskKeys":[BOARD_TASK],
                    "historyDelta":[{"scope":scope,"key":BOARD_TASK,"title":"Review prototype","formerTitles":["Prototype draft"],
                        "status":"completed","changedRevision":7,"changedAt":5}],
                },
            }),
            "report-progress-head",
        );
        let history_prefix = |revision: u64| {
            let parts = format!(r#"[{board_path}, "{CONVERSATION}", {revision}]"#);
            format!("1:{}:", tofu_project::dispatch_repo_ext::seg_key(&parts))
        };
        let active_prefix = history_prefix(1);
        let stale_prefix = history_prefix(2);
        let mut stale_scope = scope.clone();
        stale_scope["bindingRevision"] = json!(2);
        for (prefix, key, record, command) in [
            (
                active_prefix.as_str(),
                BOARD_TASK,
                json!({"scope":scope,"key":BOARD_TASK,"title":"Old cached label","changedRevision":6,"changedAt":4}),
                "report-progress-index-behind",
            ),
            (
                active_prefix.as_str(),
                ARCHIVED_TASK,
                json!({"scope":scope,"key":ARCHIVED_TASK,"title":"Archive findings","status":"completed",
                    "changedRevision":6,"changedAt":4}),
                "report-progress-indexed-history",
            ),
            (
                stale_prefix.as_str(),
                STALE_TASK,
                json!({"scope":stale_scope,"key":STALE_TASK,"title":"Wrong binding task","changedRevision":6,"changedAt":4}),
                "report-progress-index-other-binding",
            ),
        ] {
            seed(
                "record.put",
                json!({
                    "namespace":"project.coordinator.progress.history.v1",
                    "key":format!("{prefix}{key}"),"user_id":1,"expected_version":0,"value":record,
                }),
                command,
            );
        }
    }

    let provider = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let address = provider.local_addr().unwrap();
    let mut catalog = super::paper_podcast_reads::routing(address, false, 1);
    catalog["document"]["models"][0]["context_window"] = json!(128000);
    catalog["document"]["offerings"][0]["context_window"] = json!(128000);
    catalog["document"]["offerings"][0]["actual_pricing"] = json!({
        "input":0,"output":0,"cache_read":0,"cache_write":0,
        "currency":"USD","unit":"per_million_tokens",
    });
    client
        .command(
            "model_routing.commit",
            catalog.as_object(),
            Some("report-local-model"),
            None,
        )
        .unwrap();
    if exercise == ReportExercise::RetainedDeadline {
        verify_retained_deadline(&root, project, &connection, &client, provider, seed);
        return;
    }
    let initial = launch_server(&root, &connection, false);
    let path = format!("/api/v4/conversations/{CONVERSATION}/turns");
    let unrelated = root.join("unrelated-project");
    std::fs::create_dir(&unrelated).unwrap();
    let escaped = request_with_body(
        initial.address,
        "POST",
        &path,
        None,
        &json!({"commandId":"report-unrelated-project","message":"Attempt to change the workspace.",
            "config":{"model":MODEL,"projectPath":unrelated,"projectPaths":[unrelated]}}).to_string(),
    );
    assert!(escaped.starts_with("HTTP/1.1 403 "), "{escaped}");
    let forged = request_with_body(
        initial.address,
        "POST",
        &path,
        None,
        &json!({"commandId":"report-forged-binding","message":"Attempt to claim another binding.",
        "config":{"model":MODEL,"projectPath":project,"_coordinatorReportScope":{
            "owner":1,"projectPath":project,"coordinatorId":CONVERSATION,"bindingRevision":2,
        }}})
        .to_string(),
    );
    assert!(forged.starts_with("HTTP/1.1 403 "), "{forged}");
    let submitted = json_response(&request_with_body(
        initial.address, "POST", &path, None,
        &json!({"commandId":"report-coordinator-turn","message":instruction,
            "config":{"model":MODEL,"projectPath":project,"projectPaths":[project],"readOnlyPaths":[]}}).to_string(),
    ), 200);
    let attempt = submitted["data"]["attempt"]["attemptId"].as_str().unwrap();
    if report_files {
        let saved =
            tofu_core_rs::engine::storage_v2::read_attempt(&client, 1, attempt, true).unwrap();
        let workspace = std::path::Path::new(saved["config"]["projectPath"].as_str().unwrap());
        std::fs::create_dir_all(workspace).unwrap();
        std::fs::write(workspace.join("findings.md"), FINDINGS).unwrap();
        std::fs::write(workspace.join("decision.pdf"), DECISION).unwrap();
        std::fs::write(workspace.join("summary.html"), SUMMARY).unwrap();
        std::fs::write(workspace.join("diagram.svg"), DIAGRAM).unwrap();
    }
    drop(initial);

    let state = root.join("data/execution-service.json");
    let log = root.join("resident-report.stderr");
    let mut resident = start_resident(&root, address, &state, &log);
    wait_for_resident_ready(&mut resident, &state, &log);
    let api = launch_server(&root, &connection, true);
    let foreign_office = sql.as_ref().filter(|_| office_live).map(|_| {
        let mut foreign = connection.clone();
        foreign["ownerId"] = json!(2);
        start_server_at_connection(
            scratch("coordinator-office-foreign"),
            foreign,
            |_, command| {
                command
                    .env("TOFU_AUTH_MODE", "multi-user")
                    .env("TOFUDB_OWNER_ID", "2");
            },
        )
    });
    let office = office_live.then(|| {
        OfficeProbe::subscribe(
            &api,
            foreign_office
                .as_ref()
                .map_or(api.address, |server| server.address),
        )
    });
    let (offer, observed) = mpsc::channel();
    let (notice_seen, observe_notice) = mpsc::channel();
    let (board_progress, board_events) = mpsc::channel();
    let (binding_replaced, wait_for_binding) = mpsc::channel();
    let responder = thread::spawn(move || {
        let receive = || {
            let (socket, _) = provider.accept().unwrap();
            socket
                .set_read_timeout(Some(HTTP_RESPONSE_TIMEOUT))
                .unwrap();
            let mut wire = BufReader::new(socket);
            let request = read_request(&mut wire);
            (wire, request)
        };
        let (mut wire, request) = receive();
        assert!(
            request["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|message| user_message_delivers(message, instruction)),
            "{request}"
        );
        if commitment_due {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs();
            // Give the real Worker time to settle before the scheduler's next due minute.
            let due = (now + HTTP_RESPONSE_TIMEOUT.as_secs() * 2).div_ceil(60) * 60;
            let text = tofu_contracts::utc::format_utc_iso8601(due as i64);
            let arguments = json!({"summary":"A deadline the Coordinator promised",
                "tasks":[{"title":"Deliver the verified findings","status":"in_progress","due":text}]});
            let id = "commit-board-deadline-fixture";
            send(
                &mut wire,
                json!({"tool_calls":[{"index":0,"id":id,
                "type":"function","function":{"name":"update_task_progress",
                    "arguments":arguments.to_string()}}]}),
                "tool_calls",
            );
            let (mut wire, followup) = receive();
            let receipt = followup["messages"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["role"] == "tool" && row["tool_call_id"] == id)
                .and_then(|row| row["content"].as_str())
                .expect("deadline board receipt");
            let receipt = serde_json::from_str::<Value>(receipt).unwrap_or_else(|_| json!(receipt));
            send(
                &mut wire,
                json!({"content":"The promise is recorded.\n[END_TURN: done]"}),
                "stop",
            );
            offer
                .send(Some(json!({"receipt":receipt,"due":due})))
                .unwrap();
            if receipt["changed"] != true {
                return;
            }
            let (mut wire, wake) = loop {
                let (mut wire, wake) = receive();
                let is_board_revival = wake["messages"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|message| message["content"].as_str())
                    .any(|text| text.contains("[Coordinator board revival]"));
                let is_due_notice = wake["messages"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|message| message["content"].as_str())
                    .map(|text| {
                        text.strip_prefix("<system_turn_context")
                            .and_then(|rest| rest.split_once("</system_turn_context>"))
                            .map(|(_, body)| body.trim_start())
                            .unwrap_or(text)
                    })
                    .any(|text| text.starts_with("[Commitment due: nonhuman notice"));
                if !is_due_notice && is_board_revival {
                    send(
                        &mut wire,
                        json!({"content":"Board check noted.\n[END_TURN: done]"}),
                        "stop",
                    );
                    continue;
                }
                break (wire, wake);
            };
            let notification = wake["messages"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|message| message["content"].as_str())
                .map(|text| {
                    text.strip_prefix("<system_turn_context")
                        .and_then(|rest| rest.split_once("</system_turn_context>"))
                        .map(|(_, body)| body.trim_start())
                        .unwrap_or(text)
                })
                .find(|text| text.starts_with("[Commitment due: nonhuman notice"));
            assert!(
                notification.is_some_and(|text| text.contains("Deliver the verified findings")),
                "{wake}"
            );
            assert!(
                wake["tools"].as_array().into_iter().flatten().all(|tool| {
                    !matches!(
                        tool["function"]["name"].as_str(),
                        Some(
                            "delegate_project_work"
                                | "dispatch_project_assignment"
                                | "spawn_agents"
                        )
                    )
                }),
                "{wake}"
            );
            send(
                &mut wire,
                json!({"content":"Checking the verified findings.\n[END_TURN: done]"}),
                "stop",
            );
            notice_seen.send(()).unwrap();
            return;
        }
        if office_board {
            let tools = request["tools"].as_array().unwrap();
            let offered = tools
                .iter()
                .any(|tool| tool["function"]["name"] == "update_task_progress");
            let arguments = json!({"summary":"Prototype verified",
                "tasks":[{"title":"Deliver prototype","status":"completed","evidence":"verified-free: coordinator board fixture"}]});
            let id = "commit-office-board-fixture";
            send(
                &mut wire,
                json!({"tool_calls":[{"index":0,"id":id,
                "type":"function","function":{"name":"update_task_progress",
                    "arguments":arguments.to_string()}}]}),
                "tool_calls",
            );
            let (mut wire, followup) = receive();
            let receipt = followup["messages"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["role"] == "tool" && row["tool_call_id"] == id)
                .and_then(|row| row["content"].as_str())
                .expect("Office board tool receipt");
            let receipt = serde_json::from_str::<Value>(receipt).unwrap_or_else(|_| json!(receipt));
            send(
                &mut wire,
                json!({"content":"Board update checked.\n[END_TURN: done]"}),
                "stop",
            );
            offer
                .send(Some(json!({"offered":offered,"tool":receipt})))
                .unwrap();
            return;
        }
        if board_writer {
            let tools = request["tools"].as_array().unwrap();
            let offered = tools
                .iter()
                .any(|tool| tool["function"]["name"] == "update_task_progress");
            let report = tools
                .iter()
                .any(|tool| tool["function"]["name"] == "report_to_user");
            let update = |mut wire: BufReader<_>, id: &'static str, arguments: Value| {
                send(
                    &mut wire,
                    json!({"tool_calls":[{"index":0,"id":id,"type":"function",
                    "function":{"name":"update_task_progress","arguments":arguments.to_string()}}]}),
                    "tool_calls",
                );
                let (wire, followup) = receive();
                let receipt = followup["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|row| row["role"] == "tool" && row["tool_call_id"] == id)
                    .and_then(|row| row["content"].as_str())
                    .expect("board tool receipt");
                let receipt =
                    serde_json::from_str::<Value>(receipt).unwrap_or_else(|_| json!(receipt));
                board_progress
                    .send(BoardFixtureEvent::ToolReceipt(id))
                    .unwrap();
                (wire, receipt)
            };
            let arguments = json!({"summary":"Prototype verified",
                "tasks":[{"title":"Deliver prototype","status":"completed","evidence":"verified-free: coordinator board fixture"}]});
            let (wire, first) = update(wire, "commit-board-fixture", arguments.clone());
            let (wire, noop) = update(wire, "same-board-fixture", arguments);
            let (wire, patch) = update(
                wire,
                "patch-board-fixture",
                json!({
                    "changes":[{"title":"Deliver prototype","progress":"Verified in storage"}],
                }),
            );
            let (wire, read) = update(wire, "read-board-fixture", json!({"read":{}}));
            let (wire, replacement) = update(
                wire,
                "remove-task-fixture",
                json!({"summary":"Prototype delivered","tasks":[],"remove_titles":["Deliver prototype"]}),
            );
            board_progress
                .send(BoardFixtureEvent::ReadyToReplaceBinding(json!({
                    "offered":offered,"reportOffered":report,"first":first,"noop":noop,
                    "patch":patch,"read":read,"replacement":replacement,
                })))
                .unwrap();
            wait_for_binding
                .recv_timeout(FIXTURE_STARTUP_TIMEOUT)
                .unwrap();
            let (mut wire, stale) = update(
                wire,
                "stale-coordinator-fixture",
                json!({"summary":"Stale Coordinator board","changes":[]}),
            );
            send(
                &mut wire,
                json!({"content":"Board update checked.\n[END_TURN: done]"}),
                "stop",
            );
            offer.send(Some(stale)).unwrap();
            return;
        }
        if !publish {
            send(
                &mut wire,
                json!({"content":"Project checkpoint verified.\n[END_TURN: done]"}),
                "stop",
            );
            offer.send(None).unwrap();
            return;
        }
        let mut arguments = json!({"title":TITLE,"message":MESSAGE,"kind":"progress"});
        if report_files {
            let schema = request["tools"]
                .as_array()
                .unwrap()
                .iter()
                .find(|tool| tool["function"]["name"] == "report_to_user")
                .unwrap();
            assert_eq!(
                schema["function"]["parameters"]["properties"]["files"]["type"],
                "array"
            );
            arguments["files"] =
                json!(["findings.md", "decision.pdf", "summary.html", "diagram.svg"]);
        }
        if task_links {
            arguments["kind"] = json!("delivery");
            arguments["tasks"] = json!([
                " prototype   DRAFT ",
                "Review prototype",
                "Archive findings",
                "Unknown title",
                "Wrong binding task",
            ]);
        }
        send(
            &mut wire,
            json!({"tool_calls":[{"index":0,"id":CALL,"type":"function",
            "function":{"name":"report_to_user","arguments":arguments.to_string()}}]}),
            "tool_calls",
        );
        let (mut wire, request) = receive();
        let receipt = request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|message| message["role"] == "tool" && message["tool_call_id"] == CALL)
            .map(|message| message["content"].clone());
        send(
            &mut wire,
            json!({"content":"Project checkpoint recorded.\n[END_TURN: done]"}),
            "stop",
        );
        offer.send(receipt).unwrap();
        if task_links || report_files {
            return;
        }
        let (mut wire, fresh) = receive();
        let messages = fresh["messages"].as_array().unwrap();
        assert!(
            messages
                .iter()
                .any(|message| user_message_delivers(message, "Check the next project step.")),
            "{messages:?}"
        );
        assert!(
            messages.iter().any(|message| message["role"] == "assistant"
                && message["content"]
                    .as_str()
                    .is_some_and(|text| text.contains("Project checkpoint recorded."))),
            "{messages:?}"
        );
        assert!(
            !messages.iter().any(|message| message["role"] == "assistant"
                && message["content"]
                    .as_str()
                    .is_some_and(|text| text.contains(MESSAGE))),
            "{messages:?}"
        );
        send(
            &mut wire,
            json!({"content":"Next step verified.\n[END_TURN: done]"}),
            "stop",
        );
    });
    if board_writer {
        let mut last_receipt = "none";
        let receipts = loop {
            let event = board_events
                .recv_timeout(FIXTURE_STARTUP_TIMEOUT)
                .unwrap_or_else(|error| {
                    panic!(
                        "board fixture stopped after {last_receipt}: {error}\n{}",
                        std::fs::read_to_string(&log).unwrap()
                    )
                });
            match event {
                BoardFixtureEvent::ToolReceipt(id) => last_receipt = id,
                BoardFixtureEvent::ReadyToReplaceBinding(receipts) => break receipts,
            }
        };
        let encoded: String = project.bytes().map(|byte| format!("%{byte:02X}")).collect();
        let progress = json_response(
            &get(
                api.address,
                &format!("/api/v4/project/coordination/progress?path={encoded}"),
            ),
            200,
        );
        assert!(
            receipts["reportOffered"] == true && receipts["offered"] == true,
            "native Coordinator board tool missing: {receipts}"
        );
        assert_eq!(receipts["first"]["changed"], true, "{receipts}");
        assert_eq!(receipts["noop"]["changed"], false, "{receipts}");
        assert_eq!(receipts["patch"]["changed"], true, "{receipts}");
        assert_eq!(
            receipts["read"]["tasks"][0]["title"], "Deliver prototype",
            "{receipts}"
        );
        assert_eq!(
            receipts["read"]["tasks"][0]["progress"], "Verified in storage",
            "{receipts}"
        );
        assert!(!receipts["read"]
            .as_object()
            .unwrap()
            .contains_key("revision"));
        assert_eq!(receipts["replacement"]["changed"], true, "{receipts}");
        assert_eq!(progress["data"]["board"]["revision"], 3, "{progress}");
        assert_eq!(progress["data"]["board"]["tasks"], json!([]), "{progress}");
        let history = json_response(
            &get(
                api.address,
                &format!("/api/v4/project/coordination/progress/history?path={encoded}"),
            ),
            200,
        );
        assert!(
            history["data"]["tasks"]
                .as_array()
                .unwrap()
                .iter()
                .any(|record| {
                    record["title"] == "Deliver prototype"
                        && record["onBoard"] == false
                        && record["progress"] == "Verified in storage"
                        && record["key"] == receipts["read"]["taskKeys"][0]
                }),
            "{history}"
        );
        let head_request = json!({
            "namespace":"project.coordinator.progress.v1", "user_id":1,
            "key":format!("1:{}", tofu_project::dispatch_repo_ext::seg_key(&json!(project).to_string())),
        });
        let head = client
            .query("record.get", head_request.as_object(), None, None)
            .unwrap();
        let task = format!("conversation-attempt:{attempt}");
        let worker_payload = json!({"user_id":1,"task_id":task});
        let worker = client
            .query("worker_job.get", worker_payload.as_object(), None, None)
            .unwrap();
        let turn = submitted["data"]["turn"]["turnId"]
            .as_str()
            .expect("submitted Turn");
        let mut next_head = head["value"].clone();
        next_head["board"]["summary"] = json!("Verified the durable receipt");
        next_head["board"]["revision"] = json!(4);
        next_head["board"]["updatedAt"] =
            json!(next_head["board"]["updatedAt"].as_u64().unwrap() + 1);
        next_head["historyDelta"] = json!([]);
        let command = json!({
            "namespace":head_request["namespace"], "user_id":1, "key":head_request["key"],
            "expected_version":3,
            "coordinator_board_write":{
                "scope":next_head["scope"],"turn_id":turn,"attempt_id":attempt,"task_id":task,
                "worker_claim":{"worker_id":worker["claimOwner"],"fencing_token":worker["fencingToken"]},
                "expected_version":3,"head":next_head,
            },
        });
        let commit =
            |payload: &Value, id| client.command("record.put", payload.as_object(), Some(id), None);
        let commit_id = "board-fixture-replay";
        let accepted = commit(&command, commit_id).expect("real fenced board mutation");
        assert_eq!(accepted["version"], 4, "{accepted}");
        assert_eq!(commit(&command, commit_id).unwrap(), accepted);
        let stale_version = commit(&command, "board-fixture-stale-version").unwrap_err();
        assert_eq!(stale_version.code, "database_conflict", "{stale_version:?}");
        let mut next_command = command.clone();
        next_command["expected_version"] = json!(4);
        next_command["coordinator_board_write"]["expected_version"] = json!(4);
        next_command["coordinator_board_write"]["head"]["board"]["revision"] = json!(5);
        next_command["coordinator_board_write"]["head"]["board"]["updatedAt"] =
            json!(next_head["board"]["updatedAt"].as_u64().unwrap() + 1);
        let mut forged_lease = next_command.clone();
        forged_lease["coordinator_board_write"]["worker_claim"]["fencing_token"] =
            json!(worker["fencingToken"].as_u64().unwrap() + 1);
        assert!(commit(&forged_lease, "board-fixture-forged-lease").is_err());

        seed(
            "record.put",
            json!({
                "namespace":"project.coordination.binding.v1", "key":format!("1:{binding}"),
                "user_id":1, "expected_version":1, "value":{
                    "user_id":1,"projectPath":project,"conversationId":"coordinator-replacement-conversation",
                },
            }),
            "advance-board-coordinator-binding",
        );
        assert!(commit(&next_command, "board-fixture-stale-binding").is_err());
        assert_eq!(commit(&command, commit_id).unwrap(), accepted);
        binding_replaced.send(()).unwrap();
        let refusal = observed
            .recv_timeout(FIXTURE_STARTUP_TIMEOUT)
            .unwrap()
            .unwrap();
        assert!(
            refusal.to_string().contains("board or binding changed"),
            "{refusal}"
        );
        wait_for_resident_attempt(&client, attempt, &mut resident, &log);
        responder.join().unwrap();
        let head = client
            .query("record.get", head_request.as_object(), None, None)
            .unwrap();
        assert_eq!(head["version"], 4, "{head}");
        assert_eq!(head["value"]["scope"]["bindingRevision"], 1, "{head}");
        let visible = json_response(
            &get(
                api.address,
                &format!("/api/v4/project/coordination/progress?path={encoded}"),
            ),
            200,
        );
        assert!(visible["data"]["board"].is_null(), "{visible}");

        return;
    }
    let receipt = observed
        .recv_timeout(FIXTURE_STARTUP_TIMEOUT)
        .unwrap_or_else(|error| panic!("{error}\n{}", std::fs::read_to_string(&log).unwrap()));
    wait_for_resident_attempt(&client, attempt, &mut resident, &log);
    let settled =
        tofu_core_rs::engine::storage_v2::read_attempt(&client, 1, attempt, true).unwrap();
    assert_eq!(
        settled["config"]["_coordinatorReportScope"],
        json!({
            "owner":1,"projectPath":project,"coordinatorId":CONVERSATION,"bindingRevision":1,
        })
    );
    if commitment_due {
        let submission = receipt.unwrap();
        assert_eq!(
            submission["receipt"]["changed"], true,
            "The model's dated commitment was not persisted: {submission}"
        );
        let due = submission["due"].as_u64().unwrap();
        let owner_tasks = json!({"user_id":1,"include_disabled":true});
        let scheduled = client
            .query("scheduler.task.list", owner_tasks.as_object(), None, None)
            .unwrap();
        assert!(
            scheduled.as_array().unwrap().iter().any(|task| {
                task["task_type"] == "coordinator_commitment_due"
                    && task["target_conv_id"] == CONVERSATION
            }),
            "The committed deadline did not arm its owned schedule: {scheduled}"
        );
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        observe_notice
            .recv_timeout(Duration::from_secs(due.saturating_sub(now)) + FIXTURE_STARTUP_TIMEOUT)
            .unwrap_or_else(|error| {
                panic!(
                    "The due wake did not reach the Coordinator model: {error}\n{}",
                    std::fs::read_to_string(&log).unwrap()
                )
            });
        let encoded: String = project.bytes().map(|byte| format!("%{byte:02X}")).collect();
        let saved = json_response(
            &get(
                api.address,
                &format!("/api/v4/project/coordination/progress?path={encoded}"),
            ),
            200,
        );
        let history = json_response(
            &get(
                api.address,
                &format!("/api/v4/project/coordination/progress/history?path={encoded}"),
            ),
            200,
        );
        assert!(
            history["data"]["tasks"]
                .as_array()
                .unwrap()
                .iter()
                .any(|task| {
                    task["title"] == "Deliver the verified findings"
                        && task["dueAt"] == due * 1000
                        && task["onBoard"] == true
                }),
            "{history}"
        );
        let commitment = &saved["data"]["commitments"][0];
        assert_eq!(commitment["dueAt"], due * 1000, "{saved}");
        assert_eq!(commitment["wake"]["disposition"], "started", "{saved}");
        assert_eq!(commitment["wake"]["via"], "notice", "{saved}");
        assert!(
            commitment["wake"]["commandId"]
                .as_str()
                .is_some_and(|id| id.starts_with("commitment-due:")),
            "{saved}"
        );
        let settled = client
            .query("scheduler.task.list", owner_tasks.as_object(), None, None)
            .unwrap();
        let rows: Vec<_> = settled
            .as_array()
            .unwrap()
            .iter()
            .filter(|task| {
                task["task_type"] == "coordinator_commitment_due"
                    && task["target_conv_id"] == CONVERSATION
            })
            .collect();
        assert_eq!(rows.len(), 1, "{settled}");
        let row = rows[0];
        assert!(row["enabled"] == false || row["enabled"] == 0, "{row}");
        assert_eq!(row["last_result"], "started", "{row}");
        let claim = json!({"user_id":1,"task_id":row["last_execution_task_id"]});
        let task = client
            .query("worker_job.get", claim.as_object(), None, None)
            .unwrap();
        assert_eq!(task["payload"]["principal"]["kind"], "system", "{task}");
        assert_eq!(task["payload"]["principal"]["owner_user_id"], 1, "{task}");
        assert_eq!(task["payload"]["principal"]["scopes"], json!([]), "{task}");
        responder.join().unwrap();
        return;
    }
    if office_board {
        let mut probe = office.expect("Office subscription");
        let receipt = receipt.unwrap();
        assert!(
            receipt["offered"] == true && receipt["tool"]["changed"] == true,
            "{receipt}"
        );
        let frame =
            OfficeProbe::receive_fact(&mut probe.owner, "board").expect("committed board delta");
        assert_eq!(frame["type"], "office.fact");
        assert_eq!(frame["fact"], "board");
        assert_eq!(frame["source"], "task_board");
        assert_eq!(frame["state"], "set");
        assert_eq!(frame["userId"], 1);
        assert_eq!(frame["streamId"], probe.baseline["streamId"]);
        assert!(
            frame["seq"].as_u64().unwrap() > probe.baseline["seq"].as_u64().unwrap(),
            "{frame}"
        );
        assert_eq!(frame["key"], format!("board:{project}"));
        assert_eq!(frame["revision"], 1);
        assert_eq!(frame["conversationId"], CONVERSATION);
        assert!(!frame.to_string().contains("Deliver prototype"));
        office_barrier(&mut probe.other, 2);
        office_barrier_ignoring_busy(&mut probe.owner, 2);
        let current = json_response(&get(api.address, "/api/v4/router/office"), 200);
        assert!(
            current["data"]["seq"].as_u64().unwrap() >= frame["seq"].as_u64().unwrap(),
            "{current}"
        );
        assert!(
            current["data"]["facts"]
                .as_array()
                .unwrap()
                .iter()
                .any(|fact| fact["key"] == frame["key"]),
            "{current}"
        );
        assert_eq!(current["data"]["coverage"]["boards"], "complete");
        assert_eq!(current["data"]["coverage"]["reports"], "complete");
        let persistent_facts: Vec<Value> = current["data"]["facts"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|fact| fact["fact"] != "busy")
            .cloned()
            .collect();
        drop(probe);
        drop(api);
        let restarted = launch_server(&root, &connection, true);
        let cold = json_response(&get(restarted.address, "/api/v4/router/office"), 200);
        assert_ne!(cold["data"]["streamId"], current["data"]["streamId"]);
        assert_eq!(cold["data"]["seq"], 0);
        let cold_persistent: Vec<Value> = cold["data"]["facts"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|fact| fact["fact"] != "busy")
            .cloned()
            .collect();
        assert_eq!(cold_persistent, persistent_facts);
        responder.join().unwrap();
        return;
    }
    if !publish {
        responder.join().unwrap();
        let conversation_query =
            json!({"user_id":1,"conv_id":CONVERSATION,"derive_messages":false});
        let read_revision = || {
            client
                .query(
                    "conversation.get",
                    conversation_query.as_object(),
                    None,
                    None,
                )
                .unwrap()["metadata"]["rev"]
                .clone()
        };
        let revision = read_revision();
        seed(
            "record.put",
            json!({
                "namespace":"project.coordination.binding.v1","key":format!("1:{binding}"),
                "user_id":1,"expected_version":1,"value":{
                    "user_id":1,"projectPath":project,"conversationId":CONVERSATION,
                },
            }),
            "advance-coordinator-binding",
        );
        let stale = json!({
            "user_id":1,"conversation_id":CONVERSATION,"lane_id":"main",
            "input_actor":"human","output_actor":"assistant",
            "command_id":"stale-coordinator-turn","input_projection":{"content":"stale"},
            "dispatch_worker":true,"dispatch_mode":"conversation_executor",
            "expected_conversation_revision":revision,
            "dispatch_principal":settled["config"]["_conversationExecutionIdentity"]["principal"],
            "config":settled["config"],
        });
        let refusal = client
            .command(
                "turn.create_pair",
                stale.as_object(),
                Some("stale-coordinator-turn"),
                None,
            )
            .unwrap_err();
        assert_eq!(refusal.code, "database_conflict", "{refusal:?}");
        assert_eq!(read_revision(), revision);
        return;
    }
    let encoded: String = project.bytes().map(|byte| format!("%{byte:02X}")).collect();
    let mut reports = json_response(
        &get(
            api.address,
            &format!("/api/v4/project/coordination/reports?path={encoded}"),
        ),
        200,
    );
    let receipt = receipt.expect("the model received the report tool receipt");
    let receipt: Value = serde_json::from_str(receipt.as_str().expect("tool receipt text"))
        .unwrap_or_else(|error| panic!("invalid report tool receipt {receipt}: {error}"));
    assert_eq!(receipt["published"], true, "{receipt}");
    assert_eq!(receipt["conversationId"], CONVERSATION, "{receipt}");
    assert_eq!(reports["data"]["latest"]["turnId"], receipt["turnId"]);
    assert_eq!(
        reports["data"]["latest"]["title"], TITLE,
        "receipt={receipt:?}, reports={reports}"
    );
    assert_eq!(
        reports["data"]["latest"]["content"],
        format!("{TITLE}\n\n{MESSAGE}")
    );
    assert_eq!(reports["data"]["unread"], true);
    if let Some(office) = office {
        office.verify_publish_and_read(&api, project, &reports["data"]["latest"]);
        reports["data"]["unread"] = json!(false);
    }
    drop(api);
    let cold_api = launch_server(&root, &connection, true);
    let reopened = json_response(
        &get(
            cold_api.address,
            &format!("/api/v4/project/coordination/reports?path={encoded}"),
        ),
        200,
    );
    assert_eq!(reopened["data"], reports["data"]);
    if task_links {
        let tasks = json!([
            {"key":BOARD_TASK,"title":"Review prototype"},
            {"key":ARCHIVED_TASK,"title":"Archive findings"},
        ]);
        assert_eq!(receipt["tasks"], tasks, "{receipt}");
        assert_eq!(
            receipt["unlinked_tasks"],
            json!(["Unknown title", "Wrong binding task"])
        );
        let turn_id = receipt["turnId"].as_str().unwrap();
        for key in [BOARD_TASK, ARCHIVED_TASK] {
            let deliverables = json_response(&get(cold_api.address, &format!(
                "/api/v4/project/coordination/deliverables?path={encoded}&conversationId={CONVERSATION}&task={key}"
            )), 200);
            let report = deliverables["data"]["items"]
                .as_array()
                .unwrap()
                .iter()
                .find(|item| item["id"] == format!("report:{turn_id}"))
                .unwrap_or_else(|| {
                    panic!("Missing/report in task-filtered deliverables: {deliverables}")
                });
            assert_eq!(report["tasks"], tasks, "{deliverables}");
        }
        let quoted = serde_json::to_string(project).unwrap();
        let parts = format!(r#"[{quoted}, "{CONVERSATION}"]"#);
        let prefix = format!("1:{}:", tofu_project::dispatch_repo_ext::seg_key(&parts));
        let query =
            json!({"namespace":"project.coordinator.report_links.v1","prefix":prefix,"user_id":1});
        assert_eq!(
            client
                .query("record.list", query.as_object(), None, None)
                .unwrap(),
            json!([])
        );
        responder.join().unwrap();
        return;
    }
    if report_files {
        let files = receipt["files"]
            .as_array()
            .unwrap_or_else(|| panic!("{receipt}"));
        assert_eq!(files.len(), 4, "{receipt}");
        for (file, filename, kind, mime, expected_body) in [
            (
                &files[0],
                "findings.md",
                "document",
                "text/markdown",
                FINDINGS,
            ),
            (
                &files[1],
                "decision.pdf",
                "file",
                "application/pdf",
                DECISION,
            ),
            (&files[2], "summary.html", "document", "text/plain", SUMMARY),
            (&files[3], "diagram.svg", "document", "text/plain", DIAGRAM),
        ] {
            assert_eq!(file["filename"], filename, "{receipt}");
            assert_eq!(file["kind"], kind, "{receipt}");
            let query =
                json!({"user_id":1,"artifact_id":file["artifactId"],"include_content":true});
            let artifact = client
                .query("artifact.get", query.as_object(), None, None)
                .unwrap();
            assert_eq!(
                artifact["meta"]["responseFile"]["filename"], filename,
                "{artifact}"
            );
            let artifact_id = file["artifactId"].as_str().unwrap();
            let download = get(
                cold_api.address,
                &format!("/api/artifacts/{artifact_id}/download"),
            );
            let (headers, body) = download.split_once("\r\n\r\n").unwrap();
            assert!(headers.starts_with("HTTP/1.1 200 "), "{headers}");
            assert!(
                headers.contains(&format!("content-type: {mime}")),
                "{headers}"
            );
            assert_eq!(body, expected_body, "{headers}");
        }
        let turn_id = receipt["turnId"].as_str().unwrap();
        let deliverables = json_response(
            &get(
                cold_api.address,
                &format!(
            "/api/v4/project/coordination/deliverables?path={encoded}&conversationId={CONVERSATION}"
        ),
            ),
            200,
        );
        let report = deliverables["data"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["id"] == format!("report:{turn_id}"))
            .unwrap_or_else(|| panic!("Missing report in deliverables: {deliverables}"));
        assert_eq!(report["files"], receipt["files"], "{deliverables}");
        responder.join().unwrap();
        return;
    }
    let followup = json_response(&request_with_body(
        cold_api.address, "POST", &path, None,
        &json!({"commandId":"report-coordinator-followup","message":"Check the next project step.",
            "parentTurnId":receipt["turnId"],"requireParentIsLaneTail":true,
            "config":{"model":MODEL,"projectPath":project,"projectPaths":[project]}}).to_string(),
    ), 200);
    assert_eq!(
        followup["data"]["submittedTurn"]["parentTurnId"],
        receipt["turnId"]
    );
    let attempt = followup["data"]["attempt"]["attemptId"].as_str().unwrap();
    wait_for_resident_attempt(&client, attempt, &mut resident, &log);
    responder.join().unwrap();
}

struct OfficeProbe {
    owner: TcpStream,
    other: TcpStream,
    baseline: Value,
}

impl OfficeProbe {
    fn subscribe(server: &RunningServer, foreign: SocketAddr) -> Self {
        let token = super::knowledge_batch_upload::OTHER_KEY;
        let identity = json_response(
            &request_with_token(foreign, "GET", "/api/v4/keys/whoami", Some(token)),
            200,
        );
        assert_eq!(identity["data"]["owner_id"], 2, "{identity}");
        let mut owner = office_socket(server.address, None);
        let mut other = office_socket(foreign, Some(token));
        for socket in [&mut owner, &mut other] {
            office_send(socket, json!({"action":"subscribe","channel":"office"}));
            office_barrier(socket, 1);
        }
        if foreign != server.address {
            let other_baseline = json_response(
                &request_with_token(foreign, "GET", "/api/v4/router/office", Some(token)),
                200,
            );
            assert_eq!(other_baseline["data"]["facts"], json!([]));
        }
        let baseline =
            json_response(&get(server.address, "/api/v4/router/office"), 200)["data"].clone();
        // Living-office projection includes live `busy` attempt facts for the active
        // Coordinator turn; no report or board facts exist before publication.
        let non_busy: Vec<&Value> = baseline["facts"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|fact| fact["fact"] != "busy")
            .collect();
        assert!(non_busy.is_empty(), "{baseline}");
        Self {
            owner,
            other,
            baseline,
        }
    }

    fn receive_fact(socket: &mut TcpStream, expected_fact: &str) -> Option<Value> {
        for _ in 0..8 {
            let frame = office_receive(socket)?;
            if frame["fact"] == expected_fact {
                return Some(frame);
            }
        }
        None
    }

    fn verify_publish_and_read(mut self, server: &RunningServer, project: &str, pointer: &Value) {
        let published = Self::receive_fact(&mut self.owner, "report");
        office_barrier(&mut self.other, 2);

        let body = json!({"path":project,"conversationId":CONVERSATION,"bindingRevision":1,
            "turnId":pointer["turnId"]});
        let read_contract = json_response(
            &request_with_body(
                server.address,
                "POST",
                "/api/v4/project/coordination/reports/read",
                None,
                &body.to_string(),
            ),
            200,
        );
        assert_eq!(read_contract["data"]["unread"], false);
        let read = Self::receive_fact(&mut self.owner, "report");
        office_barrier(&mut self.other, 3);

        assert!(published.is_some() && read.is_some(),
            "native commits did not publish both Office facts: publication={published:?}, read={read:?}");
        let mut prev_seq = self.baseline["seq"].as_u64().unwrap();
        for (frame, unread) in [(published.unwrap(), true), (read.unwrap(), false)] {
            assert_eq!(frame["type"], "office.fact");
            assert_eq!(frame["fact"], "report");
            assert_eq!(frame["channel"], "office");
            assert_eq!(frame["taskId"], "__office__");
            assert_eq!(frame["state"], "set");
            assert_eq!(frame["userId"], 1);
            assert_eq!(frame["streamId"], self.baseline["streamId"]);
            let seq = frame["seq"].as_u64().unwrap();
            assert!(seq > prev_seq, "expected seq > {prev_seq}, got {seq}");
            prev_seq = seq;
            assert_eq!(frame["conversationId"], CONVERSATION);
            assert_eq!(
                frame["key"],
                format!(
                    "report:{CONVERSATION}:{}",
                    pointer["turnId"].as_str().unwrap()
                )
            );
            assert_eq!(frame["turnId"], pointer["turnId"]);
            assert_eq!(frame["projectPath"], project);
            assert_eq!(frame["source"], "coordinator_report");
            assert_eq!(frame["unread"], unread);
            assert!(!frame.to_string().contains(TITLE));
            assert!(!frame.to_string().contains(MESSAGE));
        }
        let current = json_response(&get(server.address, "/api/v4/router/office"), 200);
        assert_eq!(current["data"]["streamId"], self.baseline["streamId"]);
        assert!(current["data"]["seq"].as_u64().unwrap() >= prev_seq);
        let report_fact = current["data"]["facts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|fact| fact["fact"] == "report")
            .unwrap_or_else(|| panic!("missing report fact in {current}"));
        assert_eq!(report_fact["unread"], false);
        office_barrier_ignoring_busy(&mut self.owner, 4);
    }
}

fn office_socket(address: SocketAddr, bearer: Option<&str>) -> TcpStream {
    let mut socket = TcpStream::connect(address).unwrap();
    socket
        .set_read_timeout(Some(HTTP_RESPONSE_TIMEOUT))
        .unwrap();
    let authorization = bearer
        .map(|token| format!("Authorization: Bearer {token}\r\n"))
        .unwrap_or_default();
    write!(
        socket,
        "GET /api/push HTTP/1.1\r\nHost: {address}\r\nOrigin: http://{address}\r\n\
        Upgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\n\
        Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Protocol: tofu.push.v1\r\n\
        {authorization}\r\n"
    )
    .unwrap();
    let mut headers = Vec::new();
    while !headers.ends_with(b"\r\n\r\n") {
        let mut byte = [0];
        socket.read_exact(&mut byte).unwrap();
        headers.push(byte[0]);
    }
    assert!(
        headers.starts_with(b"HTTP/1.1 101 "),
        "{}",
        String::from_utf8_lossy(&headers)
    );
    socket
}

fn office_send(socket: &mut TcpStream, value: Value) {
    let text = value.to_string();
    assert!(text.len() < 126);
    let mask = [0x37, 0xfa, 0x21, 0x3d];
    let mut wire = vec![0x81, 0x80 | text.len() as u8];
    wire.extend(mask);
    wire.extend(
        text.bytes()
            .enumerate()
            .map(|(index, byte)| byte ^ mask[index % 4]),
    );
    socket.write_all(&wire).unwrap();
}

fn office_barrier(socket: &mut TcpStream, stamp: u64) {
    office_send(socket, json!({"action":"ping","t":stamp}));
    assert_eq!(
        office_receive(socket),
        Some(json!({"type":"pong","channel":"system","t":stamp}))
    );
}

fn office_barrier_ignoring_busy(socket: &mut TcpStream, stamp: u64) {
    let expected = json!({"type":"pong","channel":"system","t":stamp});
    office_send(socket, json!({"action":"ping","t":stamp}));
    for _ in 0..8 {
        let Some(frame) = office_receive(socket) else {
            break;
        };
        if frame == expected {
            return;
        }
        assert_eq!(frame["fact"], "busy", "unexpected non-busy frame: {frame}");
    }
    panic!("office socket did not acknowledge ping {stamp}");
}

fn office_receive(socket: &mut TcpStream) -> Option<Value> {
    socket
        .set_read_timeout(Some(Duration::from_secs(4)))
        .unwrap();
    let mut byte = [0];
    if let Err(error) = socket.read_exact(&mut byte) {
        assert!(
            matches!(
                error.kind(),
                std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
            ),
            "{error}"
        );
        return None;
    }
    assert_eq!(byte[0], 0x81);
    socket.read_exact(&mut byte).unwrap();
    let length = match byte[0] {
        126 => {
            let mut length = [0; 2];
            socket.read_exact(&mut length).unwrap();
            usize::from(u16::from_be_bytes(length))
        }
        length if length < 126 => usize::from(length),
        length => panic!("Unexpected frame size indicator {length}"),
    };
    let mut bytes = vec![0; length];
    socket.read_exact(&mut bytes).unwrap();
    Some(serde_json::from_slice(&bytes).unwrap())
}
