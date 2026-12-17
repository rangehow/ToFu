//! Public task detail and event paging for an ordinary running Attempt.

use super::*;

const TOKEN: &str = "tofu_live_owned_current_conversation_task";
const FOREIGN_TOKEN: &str = "tofu_live_foreign_current_conversation_task";
const CONVERSATION: &str = "current-task-read";
const PARTIAL: &str = "This task is still running";
const FOLLOWUP: [&str; 2] = [" and the next delta", " after the first read"];

fn open_task_sse(app: &ComposedHttp, path: &str) -> (BufReader<TcpStream>, bool) {
    let mut socket = TcpStream::connect(app.address).unwrap();
    socket.set_read_timeout(Some(WATCHDOG)).unwrap();
    write!(
        socket,
        "GET {path} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {TOKEN}\r\nConnection: close\r\n\r\n",
        app.address,
    )
    .unwrap();
    let mut reader = BufReader::new(socket);
    let mut status = String::new();
    reader.read_line(&mut status).unwrap();
    if !status.starts_with("HTTP/1.1 200 ") {
        let mut response = String::new();
        reader.read_to_string(&mut response).unwrap();
        panic!("GET {path}: {status}{response}");
    }
    let mut headers = String::new();
    loop {
        let mut line = String::new();
        assert!(reader.read_line(&mut line).unwrap() > 0);
        if line == "\r\n" {
            break;
        }
        headers.push_str(&line.to_ascii_lowercase());
    }
    assert!(headers.contains("content-type: text/event-stream"));
    (reader, headers.contains("transfer-encoding: chunked"))
}

fn open_task_stream(app: &ComposedHttp, path: &str) -> BufReader<TcpStream> {
    let (reader, chunked) = open_task_sse(app, path);
    assert!(chunked);
    reader
}

fn read_task_stream_event(
    reader: &mut BufReader<TcpStream>,
    pending: &mut Vec<u8>,
) -> Option<Value> {
    let deadline = Instant::now() + WATCHDOG;
    loop {
        if let Some(end) = pending.windows(2).position(|pair| pair == b"\n\n") {
            let frame: Vec<_> = pending.drain(..end + 2).collect();
            let text = std::str::from_utf8(&frame).unwrap();
            if let Some(line) = text.lines().find_map(|line| line.strip_prefix("data: ")) {
                return Some(serde_json::from_str(line).unwrap());
            }
            continue;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(
            !remaining.is_zero(),
            "Timed out waiting for a task SSE event"
        );
        reader.get_ref().set_read_timeout(Some(remaining)).unwrap();
        let mut size = String::new();
        assert!(reader.read_line(&mut size).unwrap() > 0);
        let size = usize::from_str_radix(size.trim_end(), 16).unwrap();
        if size == 0 {
            return None;
        }
        let start = pending.len();
        pending.resize(start + size, 0);
        reader.read_exact(&mut pending[start..]).unwrap();
        let mut end = [0; 2];
        reader.read_exact(&mut end).unwrap();
        assert_eq!(&end, b"\r\n");
    }
}

fn completed_stream_events(app: &ComposedHttp, path: &str) -> Vec<Value> {
    let (mut reader, chunked) = open_task_sse(app, path);
    if chunked {
        let mut pending = Vec::new();
        return std::iter::from_fn(|| read_task_stream_event(&mut reader, &mut pending)).collect();
    }
    let mut body = String::new();
    reader.read_to_string(&mut body).unwrap();
    body.lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn foreign_task_reader(
    root: &Path,
    storage: &Path,
    seed_credential: &impl Fn(&str, Value),
) -> ComposedHttp {
    seed_credential(
        "foreign-task-reader",
        json!({
            "owner_user_id":OWNER_ID+1,"tenant_id":"","credential_id":"foreign-task-reader",
            "name":"Foreign task reader","prefix":"tofu_live_","scopes":["tasks"],
            "secret_hash":format!("{:x}", sha2::Sha256::digest(FOREIGN_TOKEN)),
            "rate_limit_rpm":0,"rate_limit_tpd":0,"created_at":now_unix_ms() as f64 / 1000.0,
        }),
    );
    let mut storage_config: Value = serde_json::from_slice(&fs::read(storage).unwrap()).unwrap();
    storage_config["ownerId"] = json!(OWNER_ID + 1);
    let foreign_storage = root.join("foreign-storage.json");
    fs::write(&foreign_storage, storage_config.to_string()).unwrap();
    ComposedHttp::start_for_owner(root, &foreign_storage, None, OWNER_ID + 1)
}

enum Exit {
    Completed,
    Interrupted,
    TaskAbort,
}

fn inspection_status(body: &Value) -> u64 {
    body["status"].as_u64().unwrap_or(200)
}

fn conversation_task_request_count(body: &Value, task_id: &str) -> Option<u64> {
    body["data"]["tasks"]
        .as_array()?
        .iter()
        .find(|entry| entry["taskId"] == task_id)?["requestCount"]
        .as_u64()
}

fn read_native_trace(app: &ComposedHttp, path: &str, attempt: &Value, running: bool) -> Value {
    let body = app.request("GET", path, TOKEN, None, 200);
    let trace = &body["data"];
    assert_eq!(trace["taskId"], attempt["taskId"]);
    assert_eq!(trace["running"], running);
    assert_eq!(trace["status"], if running { "running" } else { "done" });
    let started_at = attempt["startedAt"].as_u64().expect("attempt startedAt");
    assert_eq!(trace["tStart"], started_at);
    assert_eq!(trace["eventsAvailable"], true);
    assert_eq!(trace["eventLogAvailable"], false);
    if running {
        assert_eq!(trace["tEnd"], attempt["settledAt"]);
        assert_eq!(trace["source"], "attempt-receipts");
        assert_eq!(trace["coverage"], "partial");
        let history = trace["statusHistory"].as_array().unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0]["phase"], "round_start");
        assert!(history[0]["tStart"].as_u64().is_some());
    } else {
        // Settled native turns persist the full server-monotonic `timingTrace`
        // emitted by `LiveProjection`, so `native_trace::read` returns it directly.
        assert_eq!(trace["source"], "live-projection");
        assert_eq!(trace["clockSource"], "server-monotonic");
        assert_eq!(trace["coverage"], "full");
        let t_end = trace["tEnd"].as_u64().expect("settled trace tEnd");
        let total_ms = trace["totalMs"].as_u64().expect("settled trace totalMs");
        assert_eq!(t_end.saturating_sub(started_at), total_ms);
        assert!(trace["summary"].is_object());
        assert_eq!(trace["summary"]["totalMs"], total_ms);
        let spans = trace["spans"].as_array().expect("settled trace spans");
        assert!(spans.iter().any(|s| s["kind"] == "turn"));
        assert!(spans.iter().any(|s| s["kind"] == "round"));
        let history = trace["statusHistory"].as_array().unwrap();
        assert!(!history.is_empty());
        assert!(history.iter().any(|h| h["phase"] == "waiting_model"));
        assert!(history.iter().all(|h| h["tStart"].as_u64().is_some()));
    }
    let serialized = trace.to_string();
    assert!(!serialized.contains("Show the live owned task."));
    assert!(!serialized.contains(PARTIAL));
    assert!(!serialized.contains(TOKEN));
    trace.clone()
}

fn exercise(
    root: &Path,
    storage: &Path,
    client: &StorageV2Client,
    seed_credential: impl Fn(&str, Value),
    seed_model: impl FnOnce(&Path, &str),
    exit: Exit,
) -> Option<String> {
    seed_credential(
        "current-task-reader",
        json!({
            "owner_user_id":OWNER_ID,"tenant_id":"","credential_id":"current-task-reader",
            "name":"Current task reader","prefix":"tofu_live_","scopes":["chat","conversations","tasks"],
            "secret_hash":format!("{:x}", sha2::Sha256::digest(TOKEN)),"rate_limit_rpm":0,
            "rate_limit_tpd":0,"created_at":now_unix_ms() as f64 / 1000.0,
        }),
    );
    let (release, resume) = mpsc::channel();
    let resume = Mutex::new(resume);
    let provider = MockHttpServer::start(move |mut socket| {
        let request = read_http_post_json(&mut socket);
        assert_eq!(
            request["messages"].as_array().unwrap().last().unwrap()["content"],
            "Show the live owned task."
        );
        socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n").unwrap();
        sse_chunk(&mut socket, &sse_text(PARTIAL)).unwrap();
        if resume.lock().unwrap().recv_timeout(WATCHDOG).is_ok() {
            for delta in FOLLOWUP {
                sse_chunk(&mut socket, &sse_text(delta)).unwrap();
            }
        } else {
            return;
        }
        if resume.lock().unwrap().recv_timeout(WATCHDOG).is_ok() {
            let usage = json!({"choices":[],"usage":{"prompt_tokens":12,"completion_tokens":4,"total_tokens":16}});
            sse_chunk(
                &mut socket,
                &(sse_finish("stop") + &format!("data: {usage}\n\n") + "data: [DONE]\n\n"),
            )
            .unwrap();
            socket.write_all(b"0\r\n\r\n").unwrap();
        }
    });
    let release = release;
    let data = root.join("data");
    fs::create_dir_all(&data).unwrap();
    seed_model(&data, &provider.base_url());
    let state = root.join("state.json");
    let child = ResidentChild::spawn_with_state(
        storage,
        &data,
        &root.join("control.json"),
        "",
        "current-task-reader",
        root.join("engine.stderr"),
        Some(&state),
    );
    let app = ComposedHttp::start_with_resident(root, storage, Some(&state));
    let accepted = app.request(
        "POST",
        &format!("/api/v4/conversations/{CONVERSATION}/turns"),
        TOKEN,
        Some(json!({
            "commandId":"current-task-read",
            "message":{"text":"Show the live owned task."},
            "config":{"model":"gpt-4.1"},
            "conversation":{"allowCreate":true},
        })),
        200,
    );
    let turn_id = accepted["data"]["turn"]["turnId"].as_str().unwrap();
    let task_id = accepted["data"]["attempt"]["taskId"].as_str().unwrap();
    wait_until("published running Turn content", || {
        let turn = read_turn_record(client, OWNER_ID, CONVERSATION, turn_id).ok()?;
        (turn["status"] == "running" && turn["projection"]["content"] == PARTIAL).then_some(())
    });
    let path = format!("/api/v4/tasks/{task_id}");
    let task = app.request("GET", &path, TOKEN, None, 200)["data"].clone();
    assert_eq!(task["id"], task_id);
    assert_eq!(task["convId"], CONVERSATION);
    assert_eq!(task["status"], "running");
    assert_eq!(task["content"], PARTIAL);
    assert_eq!(task["readSource"], "durable");
    assert!(task["event_replay"]["retained_count"].as_u64().unwrap() > 0);
    app.request_with_auth("GET", &path, "", None, &[401]);
    app.request(
        "GET",
        "/api/v4/tasks/conversation-attempt:absent",
        TOKEN,
        None,
        404,
    );

    let events_path = format!("{path}/events");
    let first = app.request("GET", &events_path, TOKEN, None, 200)["data"].clone();
    let first_events = first["events"].as_array().unwrap();
    assert!(first_events
        .iter()
        .any(|event| event["type"] == "delta" && event["content"] == PARTIAL));
    assert_eq!(first["status"], "running");
    assert_eq!(first["done"], false);
    let cursor = first["next_cursor"].as_u64().unwrap();
    assert_eq!(cursor, task["event_replay"]["next_cursor"]);

    let inspector_list_path = format!("{path}/requests");
    let trace_path = format!("{path}/trace");
    let attempt_id = accepted["data"]["attempt"]["attemptId"].as_str().unwrap();
    let live_trace = matches!(exit, Exit::Completed).then(|| {
        app.request_with_auth("GET", &trace_path, "", None, &[401]);
        let attempt = read_attempt(client, OWNER_ID, attempt_id, false).unwrap();
        assert!(attempt["settledAt"].is_null());
        read_native_trace(&app, &trace_path, &attempt, true)
    });
    let inspector_path = format!("{inspector_list_path}/1");
    let conversation_tasks_path = format!("/api/v4/tasks/by-conv/{CONVERSATION}");
    let live_conversation_tasks = matches!(exit, Exit::Completed).then(|| {
        app.request_with_auth("GET", &conversation_tasks_path, "", None, &[401]);
        let first_page = app.request_one_of(
            "GET",
            &conversation_tasks_path,
            TOKEN,
            None,
            &[200, 404, 501, 503],
        );
        let before = now_unix_ms().saturating_add(1);
        let cursor_page = app.request_one_of(
            "GET",
            &format!("{conversation_tasks_path}?before={before}"),
            TOKEN,
            None,
            &[200, 404, 501, 503],
        );
        [first_page, cursor_page]
    });
    let live_inspection_list = matches!(exit, Exit::Completed).then(|| {
        app.request_with_auth("GET", &inspector_list_path, "", None, &[401]);
        app.request_one_of("GET", &inspector_list_path, TOKEN, None, &[200, 404, 503])
    });
    let live_inspection = matches!(exit, Exit::Completed).then(|| {
        app.request_with_auth("GET", &inspector_path, "", None, &[401]);
        assert!(first_events
            .iter()
            .any(|event| event["type"] == "round_start" && event["roundNum"] == 1));
        app.request_one_of("GET", &inspector_path, TOKEN, None, &[200, 404, 503])
    });

    let stream_path = format!("{path}/stream");
    let mut live = open_task_stream(&app, &stream_path);
    let mut stream_buffer = Vec::new();
    loop {
        let event = read_task_stream_event(&mut live, &mut stream_buffer).unwrap();
        if event["type"] == "delta" {
            assert_eq!(event["content"], PARTIAL);
            assert!(event["seq"].as_u64().unwrap() < cursor);
            break;
        }
    }
    drop(live);

    if matches!(exit, Exit::Interrupted | Exit::TaskAbort) {
        let attempt_id = accepted["data"]["attempt"]["attemptId"].as_str().unwrap();
        let attempt_abort = format!("/api/v4/attempts/{attempt_id}/abort");
        let task_abort = format!("{path}/abort");
        if matches!(exit, Exit::TaskAbort) {
            app.request_with_auth("POST", &task_abort, "", None, &[401]);
            if client.backend() == tofu_storage_client::StorageBackend::Sqlite {
                let foreign_http = foreign_task_reader(root, storage, &seed_credential);
                let refused = foreign_http.request("POST", &task_abort, FOREIGN_TOKEN, None, 404);
                assert_eq!(refused["code"], "not_found");
                assert_eq!(read_worker_job(client, task_id)["cancelSequence"], 0);
            }
            let stopped = app.request("POST", &task_abort, TOKEN, None, 200);
            assert_eq!(stopped["data"]["aborted"], true);
            assert_eq!(stopped["data"]["taskId"], task_id);
        } else {
            let stopped = app.request("POST", &attempt_abort, TOKEN, None, 200);
            assert_eq!(stopped["status"], "abort_signaled");
            assert_eq!(stopped["attemptId"], attempt_id);
        }
        let turn = wait_until("interrupted current task", || {
            let turn = read_turn_record(client, OWNER_ID, CONVERSATION, turn_id).ok()?;
            (turn["status"] == "interrupted").then_some(turn)
        });
        assert_eq!(
            turn["currentAttemptId"],
            accepted["data"]["attempt"]["attemptId"]
        );
        assert_eq!(turn["projection"]["content"], PARTIAL);
        wait_until("settled interrupted task worker", || {
            (read_worker_job(client, task_id)["status"] == "cancelled").then_some(())
        });
        drop(release);
        child.terminate_and_expect_clean_exit();
        drop(app);

        let reopened = ComposedHttp::start(root, storage);
        if matches!(exit, Exit::TaskAbort) {
            let repeated = reopened.request("POST", &task_abort, TOKEN, None, 200);
            assert_eq!(repeated["data"]["aborted"], false);
            assert_eq!(repeated["data"]["alreadyCancelled"], true);
            let exact = reopened.request("POST", &attempt_abort, TOKEN, None, 200);
            assert_eq!(exact["status"], "interrupted");
            assert_eq!(exact["alreadyTerminal"], true);
            assert_eq!(read_worker_job(client, task_id)["cancelSequence"], 1);
        }
        let event_path = format!("{events_path}?view=durable&cursor={cursor}");
        let replay = reopened.request("GET", &event_path, TOKEN, None, 200);
        let replay = &replay["data"];
        assert_eq!(replay["taskId"], task_id);
        assert_eq!(replay["done"], true);
        assert_eq!(replay["status"], "interrupted");
        assert_eq!(replay["content"], PARTIAL);
        let rows = replay["events"].as_array().unwrap();
        assert!(rows.iter().any(|event| {
            matches!(event["type"].as_str(), Some("aborted" | "done"))
                && event["seq"].as_u64().unwrap() >= cursor
        }));
        let detail = reopened.request("GET", &format!("{path}?view=durable"), TOKEN, None, 200);
        assert_eq!(detail["data"]["status"], "interrupted");
        assert_eq!(detail["data"]["content"], PARTIAL);

        let replayed =
            completed_stream_events(&reopened, &format!("{stream_path}?cursor={cursor}"));
        assert_eq!(replayed.last().unwrap()["seq"], rows.last().unwrap()["seq"]);
        let tail = replay["next_cursor"].as_u64().unwrap();
        let summary = completed_stream_events(&reopened, &format!("{stream_path}?cursor={tail}"));
        assert_eq!(summary.len(), 1);
        assert_eq!(summary[0]["status"], "interrupted");
        assert_eq!(summary[0]["content"], PARTIAL);
        assert!(summary[0]["seq"].is_null());
        return None;
    }

    release.send(()).unwrap();
    let content = format!("{PARTIAL}{}", FOLLOWUP.concat());
    wait_until("published running Turn after the first read", || {
        let turn = read_turn_record(client, OWNER_ID, CONVERSATION, turn_id).ok()?;
        (turn["status"] == "running" && turn["projection"]["content"] == content).then_some(())
    });
    let resumed = app.request(
        "GET",
        &format!("{events_path}?view=current&cursor={cursor}"),
        TOKEN,
        None,
        200,
    )["data"]
        .clone();
    let events = resumed["events"].as_array().unwrap();
    let mut next = cursor;
    let mut deltas = Vec::new();
    for event in events {
        let sequence = event["seq"].as_u64().unwrap();
        assert!(sequence >= next);
        next = sequence + 1;
        if event["type"] == "delta" {
            deltas.push(event["content"].as_str().unwrap());
        }
    }
    assert!(!deltas.is_empty());
    assert_eq!(deltas.concat(), FOLLOWUP.concat());
    assert_eq!(resumed["cursor"]["reset"], false);
    assert_eq!(resumed["caught_up"], true);
    assert_eq!(resumed["status"], "running");
    assert_eq!(resumed["done"], false);
    let caught_up = resumed["next_cursor"].as_u64().unwrap();
    assert_eq!(caught_up, next);
    let empty = app.request(
        "GET",
        &format!("{events_path}?cursor={caught_up}"),
        TOKEN,
        None,
        200,
    )["data"]
        .clone();
    assert_eq!(empty["events"], json!([]));
    assert_eq!(empty["next_cursor"], caught_up);

    let mut live = open_task_stream(&app, &format!("{stream_path}?cursor={cursor}"));
    let mut stream_buffer = Vec::new();
    let mut streamed_deltas = Vec::new();
    for expected in &deltas {
        loop {
            let event = read_task_stream_event(&mut live, &mut stream_buffer).unwrap();
            assert!(event["seq"].as_u64().unwrap() >= cursor);
            if event["type"] == "delta" {
                let chunk = event["content"].as_str().unwrap().to_owned();
                assert_eq!(chunk, *expected);
                streamed_deltas.push(chunk);
                break;
            }
        }
    }
    assert_eq!(streamed_deltas.concat(), FOLLOWUP.concat());

    if client.backend() == tofu_storage_client::StorageBackend::Sqlite {
        let mut foreign_config = tofu_storage_client::read_connection_file(storage).unwrap();
        foreign_config.owner_id = OWNER_ID + 1;
        let foreign = StorageV2Client::new(foreign_config).unwrap();
        let bounds = foreign
            .query(
                "event.bounds",
                json!({"task_id":task_id}).as_object(),
                None,
                None,
            )
            .unwrap();
        assert_eq!(
            bounds,
            json!({"retained_count":0,"base_cursor":0,"next_cursor":0})
        );
        let events = foreign
            .query(
                "event.list",
                json!({"task_id":task_id,"after_sequence":0,"limit":128}).as_object(),
                None,
                None,
            )
            .unwrap();
        assert_eq!(events, json!([]));

        let foreign_http = foreign_task_reader(root, storage, &seed_credential);
        foreign_http.request("GET", &trace_path, FOREIGN_TOKEN, None, 404);
        foreign_http.request("GET", &format!("{path}/proof"), FOREIGN_TOKEN, None, 404);
        foreign_http.request("GET", &events_path, FOREIGN_TOKEN, None, 404);
        foreign_http.request("GET", &stream_path, FOREIGN_TOKEN, None, 404);
        foreign_http.request("GET", &inspector_list_path, FOREIGN_TOKEN, None, 404);
        foreign_http.request("GET", &conversation_tasks_path, FOREIGN_TOKEN, None, 404);
        let foreign_rounds = foreign
            .query(
                "event.list",
                json!({"task_id":task_id,"types":["round_start","round_usage"]}).as_object(),
                None,
                None,
            )
            .unwrap();
        assert_eq!(foreign_rounds, json!([]));
        assert!(client
            .query(
                "event.list",
                json!({"task_id":task_id,"types":["messages_snapshot"]}).as_object(),
                None,
                None,
            )
            .is_err());
        let refused = foreign_http.request_one_of(
            "GET",
            &inspector_path,
            FOREIGN_TOKEN,
            None,
            &[200, 404, 503],
        );
        assert_eq!(inspection_status(&refused), 404);
    }

    release.send(()).unwrap();
    loop {
        let event = read_task_stream_event(&mut live, &mut stream_buffer).unwrap();
        if event["type"] == "done" {
            assert!(event["seq"].as_u64().unwrap() >= caught_up);
            break;
        }
    }
    assert!(read_task_stream_event(&mut live, &mut stream_buffer).is_none());
    wait_until("completed running-task fixture", || {
        let turn = read_turn_record(client, OWNER_ID, CONVERSATION, turn_id).ok()?;
        (turn["status"] == "completed").then_some(())
    });
    wait_until("settled running-task worker", || {
        let job = read_worker_job(client, task_id);
        (job["status"] == "succeeded").then_some(())
    });
    child.terminate_and_expect_clean_exit();
    drop(app);

    let reopened = ComposedHttp::start(root, storage);
    let settled_attempt = read_attempt(client, OWNER_ID, attempt_id, false).unwrap();
    assert!(settled_attempt["settledAt"].as_u64().is_some());
    let settled_trace = read_native_trace(&reopened, &trace_path, &settled_attempt, false);
    let replay = reopened.request(
        "GET",
        &format!("{events_path}?view=durable&cursor={caught_up}"),
        TOKEN,
        None,
        200,
    )["data"]
        .clone();
    assert_eq!(replay["done"], true);
    assert_eq!(replay["caught_up"], true);
    assert_eq!(replay["status"], "done");
    assert_eq!(replay["content"], content);
    assert!(replay["finishedAt"].as_u64().unwrap() > 0);
    assert!(replay["events"]
        .as_array()
        .unwrap()
        .iter()
        .any(|event| { event["type"] == "done" && event["seq"].as_u64().unwrap() >= caught_up }));
    assert!(replay["next_cursor"].as_u64().unwrap() > caught_up);
    assert!(replay["events"]
        .as_array()
        .unwrap()
        .iter()
        .any(|event| event["type"] == "round_usage" && event["roundNum"] == 1));
    let settled_inspection =
        reopened.request_one_of("GET", &inspector_path, TOKEN, None, &[200, 404, 503]);
    let live_inspection = live_inspection.unwrap();
    assert_eq!(
        live_trace.unwrap()["statusHistory"][0]["tStart"],
        live_inspection["data"]["ts"],
    );
    let settled_history = settled_trace["statusHistory"].as_array().unwrap();
    assert!(settled_history
        .iter()
        .any(|entry| entry["phase"] == "waiting_model" && entry["tStart"].as_u64().is_some()));
    assert_eq!(
        settled_inspection["data"]["ts"],
        live_inspection["data"]["ts"],
    );
    let settled_inspection_list =
        reopened.request_one_of("GET", &inspector_list_path, TOKEN, None, &[200, 404, 503]);
    let live_inspection_list = live_inspection_list.unwrap();
    let settled_conversation_tasks = reopened.request_one_of(
        "GET",
        &conversation_tasks_path,
        TOKEN,
        None,
        &[200, 404, 501, 503],
    );
    let [first_page, cursor_page] = live_conversation_tasks.unwrap();
    assert_eq!(first_page["data"]["hasMore"], false);
    assert_eq!(
        [first_page, cursor_page, settled_conversation_tasks].map(|body| (
            inspection_status(&body),
            conversation_task_request_count(&body, task_id),
        )),
        [(200, Some(1)); 3],
        "owned native conversation request counts on the live first page, live cursor page and cold read"
    );
    assert_eq!(
        (
            inspection_status(&live_inspection_list),
            inspection_status(&settled_inspection_list)
        ),
        (200, 200),
        "owned request list status while live and after reopening"
    );
    for (list, round) in [
        (&live_inspection_list["data"], &live_inspection["data"]),
        (
            &settled_inspection_list["data"],
            &settled_inspection["data"],
        ),
    ] {
        assert_eq!(list["taskId"], task_id);
        assert_eq!(list["requestCount"], 1);
        assert_eq!(list["eventsAvailable"], true);
        assert_eq!(list["coverage"], "full");
        assert!(list["requests"]
            .as_array()
            .is_some_and(|rows| rows.as_slice() == std::slice::from_ref(round)));
    }
    assert_eq!(
        (
            inspection_status(&live_inspection),
            inspection_status(&settled_inspection)
        ),
        (200, 200),
        "owned request inspection status while live and after reopening"
    );
    assert_eq!(settled_inspection["data"]["tokensIn"].as_u64(), Some(12));
    assert_eq!(settled_inspection["data"]["tokensOut"].as_u64(), Some(4));
    assert!(settled_inspection["data"]["model"]
        .as_str()
        .is_some_and(|model| !model.is_empty()));
    for response in [live_inspection, settled_inspection] {
        let content = &response["data"];
        assert_eq!(content["roundNum"].as_u64(), Some(1));
        assert_eq!(content["kind"].as_str(), Some("request"));
        assert_eq!(content["metadataOnly"].as_bool(), Some(true));
        assert!(content.get("headers").is_none());
        assert!(content.get("body").is_none());
        assert!(content
            .get("params")
            .and_then(Value::as_object)
            .is_none_or(serde_json::Map::is_empty));
        assert!(content
            .get("messages")
            .and_then(Value::as_array)
            .is_none_or(Vec::is_empty));
        assert!(!content.to_string().contains("Show the live owned task."));
    }
    reopened.request("GET", &format!("{path}/requests/2"), TOKEN, None, 404);
    reopened.request(
        "GET",
        &format!("{inspector_path}?kind=state"),
        TOKEN,
        None,
        404,
    );
    reopened.request(
        "GET",
        &format!("{inspector_path}?turn=unrelated"),
        TOKEN,
        None,
        404,
    );
    let completed = reopened.request("GET", &format!("{path}?view=durable"), TOKEN, None, 200);
    assert_eq!(completed["data"]["content"], content);
    assert_eq!(completed["data"]["status"], "done");

    let replayed_stream =
        completed_stream_events(&reopened, &format!("{stream_path}?cursor={caught_up}"));
    let stream_terminal = replayed_stream.last().unwrap();
    assert_eq!(stream_terminal["type"], "done");
    let observed: Vec<_> = replayed_stream
        .iter()
        .map(|event| event["seq"].clone())
        .collect();
    let expected: Vec<_> = replay["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|event| event["seq"].clone())
        .collect();
    assert_eq!(observed, expected);
    let next_cursor = replay["next_cursor"].as_u64().unwrap();
    let settled_stream =
        completed_stream_events(&reopened, &format!("{stream_path}?cursor={next_cursor}"));
    assert_eq!(settled_stream.len(), 1);
    assert_eq!(settled_stream[0]["type"], "done");
    assert_eq!(settled_stream[0]["status"], "done");
    assert_eq!(settled_stream[0]["content"], content);
    assert!(settled_stream[0]["seq"].is_null());

    let turn = read_turn_record(client, OWNER_ID, CONVERSATION, turn_id).unwrap();
    let regenerated = reopened.request(
        "POST",
        &format!("/api/v4/conversations/{CONVERSATION}/turns/{turn_id}/attempts"),
        TOKEN,
        Some(json!({
            "commandId":"regenerate-after-durable-read",
            "operation":"regenerate",
            "expectedProjectionRevision":turn["projectionRevision"],
            "config":{"model":"gpt-4.1"},
        })),
        200,
    );
    let successor_id = regenerated["data"]["attempt"]["attemptId"]
        .as_str()
        .unwrap();
    assert_ne!(successor_id, accepted["data"]["attempt"]["attemptId"]);
    let successor = read_turn_record(client, OWNER_ID, CONVERSATION, turn_id).unwrap();
    assert_eq!(successor["currentAttemptId"], successor_id);
    assert_ne!(successor["projection"]["content"], content);
    let predecessor_list = reopened.request("GET", &inspector_list_path, TOKEN, None, 200);
    assert!(predecessor_list["data"] == settled_inspection_list["data"]);
    let conversation_tasks = reopened.request("GET", &conversation_tasks_path, TOKEN, None, 200);
    assert_eq!(
        conversation_task_request_count(&conversation_tasks, task_id),
        Some(1)
    );
    let successor_task_id = regenerated["data"]["attempt"]["taskId"].as_str().unwrap();
    let predecessor_trace = reopened.request("GET", &trace_path, TOKEN, None, 200);
    assert!(predecessor_trace["data"] == settled_trace);
    let successor_trace = reopened.request(
        "GET",
        &format!("/api/v4/tasks/{successor_task_id}/trace"),
        TOKEN,
        None,
        200,
    );
    assert_eq!(successor_trace["data"]["taskId"], successor_task_id);
    assert_eq!(successor_trace["data"]["eventsAvailable"], false);
    assert!(successor_trace["data"]["tEnd"].is_null());
    assert!(successor_trace["data"]["statusHistory"].is_null());
    assert_eq!(
        conversation_task_request_count(&conversation_tasks, successor_task_id),
        Some(0),
    );
    let successor_list = reopened.request(
        "GET",
        &format!("/api/v4/tasks/{successor_task_id}/requests"),
        TOKEN,
        None,
        200,
    );
    assert_eq!(successor_list["data"]["requestCount"], 0);
    assert!(successor_list["data"]["requests"]
        .as_array()
        .is_some_and(Vec::is_empty));

    // A legacy snapshot may still be present for the predecessor. If served,
    // its content must stay bound to the predecessor after regeneration.
    let previous = reopened.request_one_of(
        "GET",
        &format!("{path}?view=durable"),
        TOKEN,
        None,
        &[200, 404, 500],
    );
    if let Some(data) = previous.get("data") {
        assert_eq!(data["content"], content);
    }
    let previous = reopened.request_one_of(
        "GET",
        &format!("{events_path}?view=durable&cursor={caught_up}"),
        TOKEN,
        None,
        &[200, 404, 500],
    );
    if let Some(data) = previous.get("data") {
        assert_eq!(data["taskId"], task_id);
        assert_eq!(data["content"], content);
    }
    Some(task_id.to_owned())
}

fn exercise_sqlite(exit: Exit) {
    let root = unique_test_dir("current-task-read-sqlite");
    let storage = root.join("storage.json");
    let sidecar = SqlSidecar::start(&root, &storage);
    let _ = exercise(
        &root,
        &storage,
        &sidecar.client(&storage),
        |id, body| sqlite_fixture_command(&sidecar.backend, "credential.create", id, body),
        |data, url| seed_sql_fixture_model_route(&sidecar.backend, data, url),
        exit,
    );
    drop(sidecar);
    fs::remove_dir_all(root).unwrap();
}

fn exercise_tofudb(exit: Exit) {
    let root = unique_test_dir("current-task-read-tofudb");
    let storage = root.join("storage.json");
    let backend = IsolatedTofuDb::open_or_init(root.join("db"));
    backend.write_storage_config(&storage);
    let client = backend.client();
    let completed_task_id = exercise(
        &root,
        &storage,
        &client,
        |id, body| {
            client
                .command("credential.create", body.as_object(), Some(id), None)
                .unwrap();
        },
        |data, url| seed_orchestration_role_model_route(&client, data, url),
        exit,
    );
    drop(client);
    let db_dir = backend.shutdown();
    if let Some(task_id) = completed_task_id {
        let foreign_owner = OWNER_ID + 1;
        let backend = IsolatedTofuDb::open_or_init_for_owner(db_dir, foreign_owner);
        backend.write_storage_config(&storage);
        let client = backend.client();
        let foreign_http = foreign_task_reader(&root, &storage, &|id, body| {
            client
                .command("credential.create", body.as_object(), Some(id), None)
                .unwrap();
        });
        let path = format!("/api/v4/tasks/{task_id}/requests");
        let task_path = format!("/api/v4/tasks/{task_id}");
        foreign_http.request(
            "GET",
            &format!("{task_path}/trace"),
            FOREIGN_TOKEN,
            None,
            404,
        );
        foreign_http.request(
            "GET",
            &format!("{task_path}/proof"),
            FOREIGN_TOKEN,
            None,
            404,
        );
        foreign_http.request("GET", &path, FOREIGN_TOKEN, None, 404);
        foreign_http.request("GET", &format!("{path}/1"), FOREIGN_TOKEN, None, 404);
        foreign_http.request(
            "GET",
            &format!("/api/v4/tasks/by-conv/{CONVERSATION}"),
            FOREIGN_TOKEN,
            None,
            404,
        );
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn public_current_owned_sqlite_conversation_task() {
    exercise_sqlite(Exit::Completed);
}

#[test]
fn public_current_owned_tofudb_conversation_task() {
    exercise_tofudb(Exit::Completed);
}

#[test]
fn public_interrupted_owned_sqlite_conversation_task() {
    exercise_sqlite(Exit::Interrupted);
}

#[test]
fn public_interrupted_owned_tofudb_conversation_task() {
    exercise_tofudb(Exit::Interrupted);
}

#[test]
fn public_task_durable_abort_sqlite() {
    exercise_sqlite(Exit::TaskAbort);
}

#[test]
fn public_task_durable_abort_tofudb() {
    exercise_tofudb(Exit::TaskAbort);
}

fn exercise_public_canonical_chat_completion(
    root: &Path,
    storage: &Path,
    key: &'static str,
    seed_credential: impl Fn(&str, Value),
    seed_model: impl FnOnce(&Path, &str),
    sqlite: bool,
) -> String {
    const PROMPT: &str = "Write a Markdown project handoff.";
    const DELIVERABLE: &str = "# Handoff\n- Build checked\n- Release ready";
    seed_credential(
        "chat-proof-owner",
        json!({
            "owner_user_id":OWNER_ID,"tenant_id":"","credential_id":"chat-proof-owner",
            "name":"Chat proof owner","prefix":"tofu_live_","scopes":["chat","tasks"],
            "secret_hash":format!("{:x}", sha2::Sha256::digest(TOKEN)), "rate_limit_rpm":0,
            "rate_limit_tpd":0,"created_at":now_unix_ms() as f64 / 1000.0,
        }),
    );
    let calls = Arc::new(AtomicU64::new(0));
    let observed = Arc::clone(&calls);
    let provider = MockHttpServer::start(move |mut socket| {
        let mut reader = BufReader::new(socket.try_clone().unwrap());
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert_eq!(line, "POST /v1/chat/completions HTTP/1.1\r\n");
        let mut payload_length = 0;
        let mut auth_count = 0;
        let mut deployment_header = false;
        loop {
            line.clear();
            assert!(reader.read_line(&mut line).unwrap() > 0);
            if line == "\r\n" {
                break;
            }
            let (header, value) = line.split_once(':').unwrap();
            let value = value.trim();
            match header.to_ascii_lowercase().as_str() {
                "authorization" => {
                    auth_count += 1;
                    assert!(
                        value.strip_prefix("Bearer ") == Some(key),
                        "provider authorization changed"
                    );
                }
                "content-length" => payload_length = value.parse().unwrap(),
                "x-precedence" => deployment_header = value == "dep",
                _ => {}
            }
        }
        assert_eq!(auth_count, 1);
        assert!(deployment_header);
        let mut bytes = vec![0; payload_length];
        reader.read_exact(&mut bytes).unwrap();
        let request: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(request["model"], "gpt-4.1-wire-routed");
        assert_eq!(request["messages"][0]["content"], PROMPT);
        observed.fetch_add(1, Ordering::SeqCst);
        let response = json!({
            "choices":[{"index":0,"message":{"role":"assistant","content":DELIVERABLE},"finish_reason":"stop"}],
            "usage":{"prompt_tokens":12,"completion_tokens":4,"total_tokens":16}
        }).to_string();
        write!(socket,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{response}",response.len()).unwrap();
    });
    let config = root.join("data").join("config");
    fs::create_dir_all(&config).unwrap();
    seed_model(
        &config,
        &format!("{}/chat/completions", provider.base_url()),
    );

    let app = ComposedHttp::start(root, storage);
    let request = json!({
        "model":{"creator_id":"openai","model_id":"gpt-4.1"},
        "routing":{"preferred_provider_id":"local_mock"},
        "messages":[{"role":"user","content":PROMPT}],
    });
    let endpoint = "/api/v4/chat/completions";
    let mut unavailable = request.clone();
    unavailable["model"]["creator_id"] = json!("unconfigured-creator");
    app.request("POST", endpoint, TOKEN, Some(unavailable), 503);
    if sqlite {
        let mut attached = request.clone();
        attached["conversation_id"] = json!(CONVERSATION);
        app.request("POST", endpoint, TOKEN, Some(attached.clone()), 422);
        attached["stream"] = json!(true);
        app.request("POST", endpoint, TOKEN, Some(attached), 422);
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let completion = app.request("POST", endpoint, TOKEN, Some(request), 200);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        completion["data"]["choices"][0]["message"]["content"],
        DELIVERABLE
    );
    let task_id = completion["data"]["task_id"].as_str().unwrap();
    drop(app);
    let reopened = ComposedHttp::start(root, storage);
    let proof = reopened.request(
        "GET",
        &format!("/api/v4/tasks/{task_id}/proof"),
        TOKEN,
        None,
        200,
    );
    let bundle = &proof["data"]["proof"];
    let digest = format!(
        "sha256:{:x}",
        sha2::Sha256::digest(
            serde_json::to_vec(&json!({"content":DELIVERABLE,"thinking":""})).unwrap()
        )
    );
    assert_eq!(bundle["subject"]["identity"]["taskId"], task_id);
    assert_eq!(bundle["subject"]["contentDigest"], digest);
    assert_eq!(bundle["contentIncluded"], false);
    assert!(!bundle.to_string().contains(PROMPT));
    assert!(!bundle.to_string().contains(DELIVERABLE));
    assert!(!bundle.to_string().contains(key));
    let events_path = format!("/api/v4/tasks/{task_id}/events");
    let events = reopened.request("GET", &events_path, TOKEN, None, 200);
    let data = &events["data"];
    let events = data["events"].as_array().unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["type"], "start");
    assert_eq!(events[1]["type"], "done");
    assert_eq!(events[1]["content"], DELIVERABLE);
    let done_sequence = events[1]["seq"].as_u64().unwrap();
    let tail = reopened.request(
        "GET",
        &format!("{events_path}?cursor={done_sequence}"),
        TOKEN,
        None,
        200,
    );
    assert_eq!(tail["data"]["events"], json!([events[1]]));
    assert_eq!(tail["data"]["next_cursor"], data["next_cursor"]);
    let frames = completed_stream_events(
        &reopened,
        &format!("/api/v4/tasks/{task_id}/stream?cursor={done_sequence}"),
    );
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0]["type"], "done");
    assert_eq!(frames[0]["content"], DELIVERABLE);
    task_id.to_owned()
}

#[test]
fn public_canonical_chat_completion_tofudb() {
    let root = unique_test_dir("canonical-chat-tofudb");
    let storage = root.join("storage.json");
    let backend = IsolatedTofuDb::open_or_init(root.join("db"));
    backend.write_storage_config(&storage);
    let client = backend.client();
    let task_id = exercise_public_canonical_chat_completion(
        &root,
        &storage,
        "orchestration-loopback-test-key",
        |id, body| {
            client
                .command("credential.create", body.as_object(), Some(id), None)
                .unwrap();
        },
        |config, url| seed_orchestration_role_model_route(&client, config, url),
        false,
    );
    drop(client);
    backend.shutdown();
    {
        let backend = IsolatedTofuDb::open_or_init_for_owner(root.join("db"), OWNER_ID + 1);
        backend.write_storage_config(&storage);
        let client = backend.client();
        let foreign = foreign_task_reader(&root, &storage, &|id, body| {
            client
                .command("credential.create", body.as_object(), Some(id), None)
                .unwrap();
        });
        foreign.request(
            "GET",
            &format!("/api/v4/tasks/{task_id}/proof"),
            FOREIGN_TOKEN,
            None,
            404,
        );
        drop(foreign);
        drop(client);
        backend.shutdown();
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn public_canonical_chat_completion_sqlite() {
    let root = unique_test_dir("canonical-chat-sqlite");
    let storage = root.join("storage.json");
    let sidecar = SqlSidecar::start(&root, &storage);
    let task_id = exercise_public_canonical_chat_completion(
        &root,
        &storage,
        SQL_MOCK_API_KEY,
        |id, body| sqlite_fixture_command(&sidecar.backend, "credential.create", id, body),
        |config, url| seed_sql_fixture_model_route(&sidecar.backend, config, url),
        true,
    );
    let foreign = foreign_task_reader(&root, &storage, &|id, body| {
        sqlite_fixture_command(&sidecar.backend, "credential.create", id, body);
    });
    foreign.request(
        "GET",
        &format!("/api/v4/tasks/{task_id}/proof"),
        FOREIGN_TOKEN,
        None,
        404,
    );
    foreign.request(
        "GET",
        &format!("/api/v4/tasks/{task_id}/events"),
        FOREIGN_TOKEN,
        None,
        404,
    );
    let foreign_storage = root.join("foreign-storage.json");
    let foreign_client = sidecar.client(&foreign_storage);
    let event_query = json!({"task_id":task_id, "after_sequence":0, "limit":10});
    assert_eq!(
        foreign_client
            .query("event.list", event_query.as_object(), None, None)
            .unwrap(),
        json!([])
    );
    let bounds_query = json!({"task_id":task_id});
    let bounds = foreign_client
        .query("event.bounds", bounds_query.as_object(), None, None)
        .unwrap();
    assert_eq!(bounds["retained_count"], 0);
    drop(foreign_client);
    drop(foreign);
    drop(sidecar);
    fs::remove_dir_all(root).unwrap();
}
fn open_chat_completion_stream(
    app: &ComposedHttp,
    request: Value,
) -> (String, BufReader<TcpStream>) {
    let (task_id, reader) = open_completion_stream(app, "/api/v4/chat/completions", request);
    (task_id.expect("stream exposes its durable task ID"), reader)
}

fn open_completion_stream(
    app: &ComposedHttp,
    path: &str,
    request: Value,
) -> (Option<String>, BufReader<TcpStream>) {
    let request = request.to_string();
    let mut socket = TcpStream::connect(app.address).unwrap();
    socket.set_read_timeout(Some(WATCHDOG)).unwrap();
    write!(socket,
        "POST {path} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {TOKEN}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{request}",
        app.address, request.len(),
    ).unwrap();
    let mut reader = BufReader::new(socket);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    assert!(line.starts_with("HTTP/1.1 200 "), "{line}");
    let mut task_id = None;
    loop {
        line.clear();
        assert!(reader.read_line(&mut line).unwrap() > 0);
        if line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("x-tofu-task-id") {
                task_id = Some(value.trim().to_owned());
            }
        }
    }
    (task_id, reader)
}

#[test]
fn public_headless_chat_stream_requires_provider_terminal_evidence() {
    const PARTIAL: &str = "A partial response";
    let root = unique_test_dir("headless-chat-terminal");
    let storage = root.join("storage.json");
    let db = IsolatedTofuDb::open_or_init(root.join("db"));
    db.write_storage_config(&storage);
    let client = db.client();
    client
        .command(
            "credential.create",
            json!({
                "owner_user_id":OWNER_ID,"tenant_id":"","credential_id":"headless-chat-terminal",
                "name":"Chat terminal owner","prefix":"tofu_live_","scopes":["chat","tasks"],
                "secret_hash":format!("{:x}",sha2::Sha256::digest(TOKEN)),
                "rate_limit_rpm":0,"rate_limit_tpd":0,"created_at":now_unix_ms() as f64 / 1000.0,
            })
            .as_object(),
            Some("headless-chat-terminal"),
            None,
        )
        .unwrap();
    let provider = MockHttpServer::start(move |mut socket| {
        let request = read_http_post_json(&mut socket);
        assert_eq!(request["model"], "gpt-4.1-wire-routed");
        assert_eq!(request["stream"], true);
        let scenario = request["messages"][0]["content"].as_str().unwrap();
        let (status, finish) = match scenario {
            "complete" => ("200 OK", true),
            "cut" => ("200 OK", false),
            "http error" => ("503 Service Unavailable", true),
            _ => panic!("unexpected provider scenario"),
        };
        write!(socket,"HTTP/1.1 {status}\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n").unwrap();
        sse_chunk(&mut socket, &sse_text(PARTIAL)).unwrap();
        if finish {
            sse_chunk(&mut socket, &(sse_finish("stop") + "data: [DONE]\n\n")).unwrap();
        }
        socket.write_all(b"0\r\n\r\n").unwrap();
    });
    let config = root.join("data/config");
    fs::create_dir_all(&config).unwrap();
    seed_orchestration_role_model_route(&client, &config, &provider.base_url());
    let app = ComposedHttp::start(&root, &storage);
    for (scenario, expected_status) in [
        ("cut", "error"),
        ("http error", "error"),
        ("complete", "done"),
    ] {
        let (task_id, mut stream) = open_chat_completion_stream(
            &app,
            json!({
                "model":{"creator_id":"openai","model_id":"gpt-4.1"},
                "messages":[{"role":"user","content":scenario}],
                "stream":true,
            }),
        );
        let mut body = String::new();
        stream.read_to_string(&mut body).unwrap();
        let snapshot = client.query(
            "task_results.replay_get",
            json!({"key":task_id,"user_id":OWNER_ID,"include_terminal_payload":true,"include_metadata":true}).as_object(),
            None,None,
        ).unwrap();
        assert_eq!(snapshot["status"], expected_status, "{scenario}: {body}");
        assert_eq!(
            body.contains(r#""finish_reason":"stop""#),
            expected_status == "done",
            "{scenario}: {body}"
        );
        assert_eq!(
            body.contains(r#""error":{"message":"#),
            expected_status == "error",
            "{scenario}: {body}"
        );
        assert!(body.contains("data: [DONE]"), "{scenario}: {body}");
    }
    drop(app);
    drop(client);
    db.shutdown();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn public_sqlite_chat_stream_settles_and_replays_after_client_disconnect() {
    use tofu_db::headless_completion_sqlite::DELTA_SCOPE;

    let root = unique_test_dir("sqlite-chat-stream-disconnect");
    let storage = root.join("storage.json");
    let sidecar = SqlSidecar::start(&root, &storage);
    let owner = sidecar.client(&storage);
    sqlite_fixture_command(
        &sidecar.backend,
        "credential.create",
        "sqlite-chat-stream",
        json!({
            "owner_user_id":OWNER_ID,"tenant_id":"","credential_id":"sqlite-chat-stream",
            "name":"SQLite stream owner","prefix":"tofu_live_","scopes":["chat","tasks"],
            "secret_hash":format!("{:x}",sha2::Sha256::digest(TOKEN)), "rate_limit_rpm":0,"rate_limit_tpd":0,
            "created_at":now_unix_ms() as f64 / 1000.0,
        }),
    );
    let foreign_http = foreign_task_reader(&root, &storage, &|id, body| {
        sqlite_fixture_command(&sidecar.backend, "credential.create", id, body);
    });
    let foreign = sidecar.client(&root.join("foreign-storage.json"));
    let (release, released) = mpsc::channel();
    let released = Mutex::new(released);
    let calls = Arc::new(AtomicU64::new(0));
    let observed = Arc::clone(&calls);
    let provider = MockHttpServer::start(move |mut socket| {
        let request = read_http_post_json(&mut socket);
        assert_eq!(request["model"], "gpt-4.1-wire-routed");
        assert_eq!(request["stream"], true);
        observed.fetch_add(1, Ordering::SeqCst);
        socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n").unwrap();
        sse_chunk(&mut socket, &sse_text("first ")).unwrap();
        if request["messages"][0]["content"] == "Truncate the stream." {
            socket.write_all(b"0\r\n\r\n").unwrap();
            return;
        }
        if released.lock().unwrap().recv_timeout(WATCHDOG).is_err() {
            return;
        }
        let tail = sse_text("second") + &sse_finish("stop") + "data: [DONE]\n\n";
        sse_chunk(&mut socket, &tail).unwrap();
        socket.write_all(b"0\r\n\r\n").unwrap();
    });
    seed_sql_fixture_model_route(
        &sidecar.backend,
        &root.join("data/config"),
        &provider.base_url(),
    );

    let app = ComposedHttp::start(&root, &storage);
    let (task_id, mut stream) = open_chat_completion_stream(
        &app,
        json!({
            "model":{"creator_id":"openai","model_id":"gpt-4.1"},
            "messages":[{"role":"user","content":"Write two fragments."}],
            "stream":true,
        }),
    );
    let first = read_task_stream_event(&mut stream, &mut Vec::new()).unwrap();
    assert_eq!(first["choices"][0]["delta"]["content"], "first ");
    let out_of_order = |actor, sequence| {
        json!({
            (DELTA_SCOPE):true,"task_id":task_id,"user_id":actor,"sequence":sequence,
            "event":{"taskId":task_id,"type":"delta","seq":sequence,"content":"unexpected"},
        })
    };
    let foreign_write = out_of_order(OWNER_ID + 1, 3);
    assert_eq!(
        foreign
            .command(
                "event.append",
                foreign_write.as_object(),
                Some("foreign-delta"),
                None
            )
            .unwrap_err()
            .code,
        "database_conflict"
    );
    let gap = out_of_order(OWNER_ID, 4);
    assert_eq!(
        owner
            .command("event.append", gap.as_object(), Some("gap-delta"), None)
            .unwrap_err()
            .code,
        "database_conflict"
    );
    drop(stream);
    release.send(()).unwrap();

    let checkpoint = wait_until("detached SQLite stream settlement", || {
        let row = owner.query(
            "task_results.replay_get",
            json!({"key":task_id,"user_id":OWNER_ID,"include_terminal_payload":true,"include_metadata":true}).as_object(),
            None,None,
        ).ok()?;
        matches!(row["status"].as_str(), Some("done" | "error" | "aborted")).then_some(row)
    });
    assert_eq!(checkpoint["status"], "done");
    assert_eq!(checkpoint["content"], "first second");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let after_terminal = out_of_order(OWNER_ID, 5);
    assert_eq!(
        owner
            .command(
                "event.append",
                after_terminal.as_object(),
                Some("closed-delta"),
                None
            )
            .unwrap_err()
            .code,
        "database_conflict"
    );
    drop(app);

    let events_path = format!("/api/v4/tasks/{task_id}/events");
    let reopened = ComposedHttp::start(&root, &storage);
    let replay = reopened.request("GET", &events_path, TOKEN, None, 200);
    let events = replay["data"]["events"].as_array().unwrap();
    assert_eq!(
        events
            .iter()
            .map(|event| event["type"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["start", "delta", "delta", "done"]
    );
    assert_eq!(
        events
            .iter()
            .map(|event| event["seq"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        [1, 2, 3, 4]
    );
    assert_eq!(events[1]["content"], "first ");
    assert_eq!(events[2]["content"], "second");
    assert_eq!(events[3]["content"], "first second");
    let remaining = completed_stream_events(
        &reopened,
        &format!("/api/v4/tasks/{task_id}/stream?cursor=3"),
    );
    assert_eq!(
        remaining
            .iter()
            .map(|event| event["type"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["delta", "done"]
    );
    foreign_http.request("GET", &events_path, FOREIGN_TOKEN, None, 404);

    let (failed_task, mut failed_stream) = open_chat_completion_stream(
        &reopened,
        json!({
            "model":{"creator_id":"openai","model_id":"gpt-4.1"},
            "messages":[{"role":"user","content":"Truncate the stream."}],
            "stream":true,
        }),
    );
    let mut body = String::new();
    failed_stream.read_to_string(&mut body).unwrap();
    assert!(body.contains(r#""error":{"message":"#));
    assert!(!body.contains(r#""finish_reason":"stop""#));
    let failure = reopened.request(
        "GET",
        &format!("/api/v4/tasks/{failed_task}/events"),
        TOKEN,
        None,
        200,
    );
    let failure_events = failure["data"]["events"].as_array().unwrap();
    assert_eq!(
        failure_events
            .iter()
            .map(|event| event["type"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["start", "delta", "error"],
    );
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    drop(reopened);
    drop(foreign_http);
    drop(foreign);
    drop(owner);
    drop(sidecar);
    fs::remove_dir_all(root).unwrap();
}

fn exercise_chat_stream_stop(
    root: &Path,
    storage: &Path,
    client: &StorageV2Client,
    seed_credential: impl Fn(Value),
    seed_model: impl FnOnce(&Path, &str),
    stop_requested: impl Fn(&str) -> bool,
) {
    seed_credential(json!({
        "owner_user_id":OWNER_ID,"tenant_id":"","credential_id":"chat-stream-stop",
        "name":"Chat stream Stop owner","prefix":"tofu_live_","scopes":["chat","tasks"],
        "secret_hash":format!("{:x}",sha2::Sha256::digest(TOKEN)), "rate_limit_rpm":0,"rate_limit_tpd":0,
        "created_at":now_unix_ms() as f64 / 1000.0,
    }));
    let (release, released) = mpsc::channel();
    let released = Mutex::new(released);
    let calls = Arc::new(AtomicU64::new(0));
    let observed = Arc::clone(&calls);
    let provider = MockHttpServer::start(move |mut socket| {
        let request = read_http_post_json(&mut socket);
        let paused = request["messages"][0]["content"] == "Pause after one fragment.";
        observed.fetch_add(1, Ordering::SeqCst);
        socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n").unwrap();
        sse_chunk(&mut socket, &sse_text("first ")).unwrap();
        if paused && released.lock().unwrap().recv_timeout(WATCHDOG).is_err() {
            return;
        }
        let tail = sse_text("second") + &sse_finish("stop") + "data: [DONE]\n\n";
        let _ = sse_chunk(&mut socket, &tail);
        let _ = socket.write_all(b"0\r\n\r\n");
    });
    let config = root.join("data/config");
    fs::create_dir_all(&config).unwrap();
    seed_model(&config, &provider.base_url());

    let snapshot = |id: &str| {
        client.query(
            "task_results.replay_get",
            json!({"key":id,"user_id":OWNER_ID,"include_terminal_payload":true,"include_metadata":true}).as_object(),
            None,None,
        ).unwrap()
    };
    let request = |text| {
        json!({
            "model":{"creator_id":"openai","model_id":"gpt-4.1"},
            "messages":[{"role":"user","content":text}],
            "stream":true,
        })
    };
    let app = ComposedHttp::start(root, storage);
    let (task_id, mut stream) =
        open_chat_completion_stream(&app, request("Pause after one fragment."));
    let first = read_task_stream_event(&mut stream, &mut Vec::new()).unwrap();
    assert_eq!(first["choices"][0]["delta"]["content"], "first ");
    drop(stream);
    let accepted = app.request(
        "POST",
        &format!("/api/v4/tasks/{task_id}/abort"),
        TOKEN,
        None,
        200,
    );
    let registered_stop = stop_requested(&task_id);
    release.send(()).unwrap();
    assert_eq!(accepted["data"]["aborted"], true);
    assert!(
        registered_stop,
        "public Stop acknowledged without an authority receipt"
    );

    let stopped = wait_until("stream Stop settlement", || {
        let row = snapshot(&task_id);
        matches!(row["status"].as_str(), Some("done" | "error" | "aborted")).then_some(row)
    });
    assert_eq!(stopped["status"], "aborted");
    assert_eq!(stopped["content"], "first ");
    drop(app);

    let reopened = ComposedHttp::start(root, storage);
    let resumed = completed_stream_events(
        &reopened,
        &format!("/api/v4/tasks/{task_id}/stream?cursor=3"),
    );
    assert_eq!(resumed.len(), 1);
    assert_eq!(resumed[0]["type"], "aborted");
    assert_eq!(resumed[0]["content"], "first ");
    let (already_done, mut complete) =
        open_chat_completion_stream(&reopened, request("Complete both fragments."));
    let mut body = String::new();
    complete.read_to_string(&mut body).unwrap();
    assert!(body.contains(r#""finish_reason":"stop""#));
    let done = snapshot(&already_done);
    assert_eq!(done["status"], "done");
    assert_eq!(done["content"], "first second");
    reopened.request(
        "POST",
        &format!("/api/v4/tasks/{already_done}/abort"),
        TOKEN,
        None,
        404,
    );
    assert!(!stop_requested(&already_done));
    assert_eq!(snapshot(&already_done)["version"], done["version"]);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[test]
fn public_headless_chat_stop_is_durable_tofudb() {
    let root = unique_test_dir("chat-stop-tofudb");
    let storage = root.join("storage.json");
    let backend = IsolatedTofuDb::open_or_init(root.join("db"));
    backend.write_storage_config(&storage);
    let client = backend.client();
    exercise_chat_stream_stop(
        &root,
        &storage,
        &client,
        |body| {
            client
                .command(
                    "credential.create",
                    body.as_object(),
                    Some("chat-stream-stop"),
                    None,
                )
                .unwrap();
        },
        |config, url| seed_orchestration_role_model_route(&client, config, url),
        |task_id| {
            client
                .query(
                    "task_results.abort_requested",
                    json!({"task_id":task_id,"user_id":OWNER_ID}).as_object(),
                    None,
                    None,
                )
                .unwrap()["requested"]
                == true
        },
    );
    drop(client);
    backend.shutdown();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn public_headless_chat_stop_is_durable_sqlite() {
    let root = unique_test_dir("chat-stop-sqlite");
    let storage = root.join("storage.json");
    let sidecar = SqlSidecar::start(&root, &storage);
    let client = sidecar.client(&storage);
    exercise_chat_stream_stop(
        &root,
        &storage,
        &client,
        |body| {
            sqlite_fixture_command(
                &sidecar.backend,
                "credential.create",
                "chat-stream-stop",
                body,
            )
        },
        |config, url| seed_sql_fixture_model_route(&sidecar.backend, config, url),
        |task_id| {
            let payload = json!({"task_id":task_id,"user_id":OWNER_ID});
            let op = &tofu_sql_authority::ops::registry()["task_results.abort_requested"];
            sidecar
                .backend
                .query(
                    |session| (op.handler)(session, payload.as_object().unwrap()),
                    Instant::now() + WATCHDOG,
                )
                .unwrap()["requested"]
                == true
        },
    );
    drop(client);
    drop(sidecar);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn public_sqlite_free_agent_text_uses_owned_catalog_and_durable_journal() {
    const OUTPUT: &str = "A deliverable from the free owner model";
    let root = unique_test_dir("sqlite-free-agent-text");
    let storage = root.join("storage.json");
    let sidecar = SqlSidecar::start(&root, &storage);
    let client = sidecar.client(&storage);
    sqlite_fixture_command(
        &sidecar.backend,
        "credential.create",
        "free-agent-text",
        json!({
            "owner_user_id":OWNER_ID,"tenant_id":"","credential_id":"free-agent-text",
            "name":"Headless agent","prefix":"tofu_live_","scopes":["agents:run","tasks"],
            "secret_hash":format!("{:x}",sha2::Sha256::digest(TOKEN)), "rate_limit_rpm":0,"rate_limit_tpd":0,
            "created_at":now_unix_ms() as f64 / 1000.0,
        }),
    );
    let calls = Arc::new(AtomicU64::new(0));
    let observed = Arc::clone(&calls);
    let provider = MockHttpServer::start(move |mut socket| {
        let request = read_http_post_json(&mut socket);
        assert_eq!(request["model"], "gpt-4.1-wire-routed");
        assert_eq!(request["stream"], false);
        assert_eq!(request["messages"][0]["content"], "Make a deliverable.");
        observed.fetch_add(1, Ordering::SeqCst);
        let wire = json!({
            "choices":[{"message":{"content":OUTPUT},"finish_reason":"stop"}],
            "usage":{"prompt_tokens":5,"completion_tokens":6,"total_tokens":11},
        })
        .to_string();
        write!(socket,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{wire}",wire.len()).unwrap();
    });
    let mut catalog = fixture_model_routing(&provider.base_url(), "");
    catalog["credentials"][0]["kind"] = json!("local_identity");
    sqlite_fixture_command(
        &sidecar.backend,
        "model_routing.commit",
        "free-agent-catalog",
        json!({
            "owner_user_id": OWNER_ID, "tenant_id": "", "expected_revision": 0,
            "updated_at": 11.0, "document": catalog,
        }),
    );
    let change_price = |input, key| {
        let scope = json!({"owner_user_id":OWNER_ID,"tenant_id":""});
        let current = client
            .query("model_routing.get", scope.as_object(), None, None)
            .unwrap();
        let mut document = current["document"].clone();
        document["revision"] = json!(current["revision"].as_u64().unwrap() + 1);
        document["offerings"][0]["actual_pricing"] = json!({
            "currency":"USD","unit":"per_million_tokens","input":input,"output":0,"cache_read":0,"cache_write":0,
        });
        sqlite_fixture_command(
            &sidecar.backend,
            "model_routing.commit",
            key,
            json!({
                "owner_user_id":OWNER_ID,"tenant_id":"","expected_revision":current["revision"],"updated_at":12.0,"document":document,
            }),
        );
    };
    let request = json!({
        "model":{"creator_id":"openai","model_id":"gpt-4.1"},"max_tokens":64,
        "messages":[{"role":"user","content":"Make a deliverable."}],
    });
    let app = ComposedHttp::start(&root, &storage);
    app.request(
        "POST",
        "/api/v4/agent/run",
        TOKEN,
        Some(request.clone()),
        503,
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    change_price(0, "free-agent-text-pricing");
    let result = app.request(
        "POST",
        "/api/v4/agent/run",
        TOKEN,
        Some(request.clone()),
        200,
    );
    assert_eq!(result["data"]["status"], "done");
    assert_eq!(result["data"]["output"], OUTPUT);
    assert_eq!(result["data"]["provider_id"], "local_mock");
    let task_id = result["data"]["task_id"].as_str().unwrap();
    assert!(task_id.starts_with("agent_"));
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    change_price(1, "paid-agent-text-pricing");
    app.request("POST", "/api/v4/agent/run", TOKEN, Some(request), 503);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    drop(app);

    let reopened = ComposedHttp::start(&root, &storage);
    let events = reopened.request(
        "GET",
        &format!("/api/v4/tasks/{task_id}/events"),
        TOKEN,
        None,
        200,
    );
    assert_eq!(events["data"]["events"][1]["type"], "done");
    assert_eq!(events["data"]["events"][1]["content"], OUTPUT);
    let proof = reopened.request(
        "GET",
        &format!("/api/v4/tasks/{task_id}/proof"),
        TOKEN,
        None,
        200,
    );
    let digest = format!(
        "sha256:{:x}",
        sha2::Sha256::digest(serde_json::to_vec(&json!({"content":OUTPUT,"thinking":""})).unwrap())
    );
    assert_eq!(proof["data"]["proof"]["subject"]["contentDigest"], digest);
    let foreign = foreign_task_reader(&root, &storage, &|id, body| {
        sqlite_fixture_command(&sidecar.backend, "credential.create", id, body);
    });
    foreign.request(
        "GET",
        &format!("/api/v4/tasks/{task_id}/proof"),
        FOREIGN_TOKEN,
        None,
        404,
    );
    drop(foreign);
    drop(reopened);
    drop(client);
    drop(sidecar);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn public_tofudb_free_agent_text_uses_structured_model_selection() {
    const OUTPUT: &str = "The canonical local model completed the task.";
    let root = unique_test_dir("tofudb-free-agent-text");
    let storage = root.join("storage.json");
    let backend = IsolatedTofuDb::open_or_init(root.join("db"));
    backend.write_storage_config(&storage);
    let client = backend.client();
    let credential = json!({
        "owner_user_id": OWNER_ID, "tenant_id": "", "credential_id": "free-agent-text",
        "name": "Headless agent", "prefix": "tofu_live_", "scopes": ["agents:run", "tasks"],
        "secret_hash": format!("{:x}", sha2::Sha256::digest(TOKEN)),
        "rate_limit_rpm": 0, "rate_limit_tpd": 0, "created_at": now_unix_ms() as f64 / 1000.0,
    });
    client
        .command(
            "credential.create",
            credential.as_object(),
            Some("free-agent-owner"),
            None,
        )
        .unwrap();

    let (observed, requests) = mpsc::channel();
    let provider = MockHttpServer::start(move |mut socket| {
        observed.send(read_http_post_json(&mut socket)).unwrap();
        let response = json!({
            "choices": [{"message": {"content": OUTPUT}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 5, "completion_tokens": 6, "total_tokens": 11},
        })
        .to_string();
        write!(
            socket,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{response}",
            response.len()
        )
        .unwrap();
    });
    let mut catalog = fixture_model_routing(&provider.base_url(), "");
    catalog["credentials"][0]["kind"] = json!("local_identity");
    catalog["offerings"][0]["actual_pricing"] = json!({
        "currency": "USD", "unit": "per_million_tokens",
        "input": 0, "output": 0, "cache_read": 0, "cache_write": 0,
    });
    let commit_catalog = |expected_revision, catalog: Value, command_id: &str| {
        let payload = json!({
            "owner_user_id": OWNER_ID, "tenant_id": "", "expected_revision": expected_revision,
            "document": catalog, "updated_at": 11.0 + f64::from(expected_revision),
        });
        client
            .command(
                "model_routing.commit",
                payload.as_object(),
                Some(command_id),
                None,
            )
            .unwrap();
    };
    commit_catalog(0, catalog.clone(), "free-agent-catalog");

    let app = ComposedHttp::start(&root, &storage);
    let request = json!({
        "model": {"creator_id": "openai", "model_id": "gpt-4.1"},
        "messages": [{"role": "user", "content": "Make a deliverable."}],
    });
    let result = app.request(
        "POST",
        "/api/v4/agent/run",
        TOKEN,
        Some(request.clone()),
        200,
    );
    let wire = requests.recv_timeout(Duration::from_secs(3)).unwrap();
    assert_eq!(wire["model"], "gpt-4.1-wire-routed");
    assert_eq!(wire["messages"], request["messages"]);
    assert_eq!(result["data"]["model"], "gpt-4.1");
    assert_eq!(result["data"]["provider_id"], "local_mock");
    assert_eq!(result["data"]["output"], OUTPUT);
    let task = result["data"]["task_id"].as_str().unwrap();

    catalog["revision"] = json!(2);
    catalog["offerings"][0]["actual_pricing"]["cache_read"] = json!(1);
    commit_catalog(1, catalog, "paid-agent-cache-pricing");
    app.request("POST", "/api/v4/agent/run", TOKEN, Some(request), 503);
    assert!(requests.try_recv().is_err());
    drop(app);

    let reopened = ComposedHttp::start(&root, &storage);
    let events = reopened.request(
        "GET",
        &format!("/api/v4/tasks/{task}/events"),
        TOKEN,
        None,
        200,
    );
    assert_eq!(events["data"]["events"][1]["type"], "done");
    assert_eq!(events["data"]["events"][1]["content"], OUTPUT);
    drop(reopened);
    drop(client);
    backend.shutdown();
    fs::remove_dir_all(root).unwrap();
}

fn exercise_blocking_provider_terminal_evidence(
    root: &Path,
    storage: &Path,
    command: impl Fn(&str, &str, Value),
    inspect: impl Fn(&str, Value) -> Value,
) {
    const UPSTREAM_PRIVATE: &str = "Do not expose raw provider failures";
    command(
        "credential.create",
        "terminal-evidence-owner",
        json!({
            "owner_user_id": OWNER_ID, "tenant_id": "", "credential_id": "terminal-evidence-owner",
            "name": "Blocking terminal evidence", "prefix": "tofu_live_",
            "scopes": ["chat", "agents:run", "tasks"],
            "secret_hash": format!("{:x}", sha2::Sha256::digest(TOKEN)),
            "rate_limit_rpm": 0, "rate_limit_tpd": 0, "created_at": now_unix_ms() as f64 / 1000.0,
        }),
    );
    let provider = MockHttpServer::start(|mut socket| {
        let call = read_http_post_json(&mut socket);
        let response = match call["messages"][0]["content"].as_str() {
            Some("provider error") => json!({"error": {"message": UPSTREAM_PRIVATE}}),
            Some("missing completion reason") => json!({
                "choices": [{"message": {"content": "This fragment is not a completion."}}]
            }),
            Some("valid tool completion") => json!({
                "choices": [{
                    "message": {"role": "assistant", "content": null, "tool_calls": [{
                        "id": "call_123", "type": "function",
                        "function": {"name": "lookup", "arguments": "{}"},
                    }]},
                    "finish_reason": "tool_calls",
                }],
            }),
            Some("valid Anthropic completion") => json!({
                "type": "message",
                "content": [{"type": "text", "text": "A complete Anthropic response."}],
                "stop_reason": "end_turn",
            }),
            Some("missing Anthropic stop reason") => json!({
                "type": "message",
                "content": [{"type": "text", "text": "A fragment."}],
            }),
            unexpected => panic!("Unexpected provider request {unexpected:?}"),
        }
        .to_string();
        write!(
            socket,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{response}",
            response.len()
        )
        .unwrap();
    });
    let mut catalog = fixture_model_routing(&provider.base_url(), "");
    catalog["credentials"][0]["kind"] = json!("local_identity");
    catalog["offerings"][0]["actual_pricing"] = json!({
        "currency": "USD", "unit": "per_million_tokens",
        "input": 0, "output": 0, "cache_read": 0, "cache_write": 0,
    });
    command(
        "model_routing.commit",
        "terminal-evidence-catalog",
        json!({
            "owner_user_id": OWNER_ID, "tenant_id": "", "expected_revision": 0,
            "updated_at": 11.0, "document": catalog.clone(),
        }),
    );
    let create_request = |prompt| {
        json!({
            "model": {"creator_id": "openai", "model_id": "gpt-4.1"},
            "messages": [{"role": "user", "content": prompt}],
        })
    };
    let app = ComposedHttp::start(root, storage);
    for path in ["/api/v4/chat/completions", "/api/v4/agent/run"] {
        for prompt in ["provider error", "missing completion reason"] {
            let failure = app.request("POST", path, TOKEN, Some(create_request(prompt)), 502);
            assert!(!failure.to_string().contains(UPSTREAM_PRIVATE));
        }
    }
    let mut tool_request = create_request("valid tool completion");
    tool_request["tools"] = json!([{
        "type": "function",
        "function": {"name": "lookup", "parameters": {"type": "object"}},
    }]);
    let tool_result = app.request(
        "POST",
        "/api/v4/chat/completions",
        TOKEN,
        Some(tool_request),
        200,
    );
    assert_eq!(
        tool_result["data"]["choices"][0]["finish_reason"],
        "tool_calls"
    );
    assert_eq!(
        tool_result["data"]["choices"][0]["message"]["tool_calls"][0]["id"],
        "call_123"
    );
    catalog["revision"] = json!(2);
    catalog["connections"][0]["protocol"] = json!("anthropic");
    command(
        "model_routing.commit",
        "anthropic-terminal-evidence-catalog",
        json!({
            "owner_user_id": OWNER_ID, "tenant_id": "", "expected_revision": 1,
            "updated_at": 12.0, "document": catalog,
        }),
    );
    let completion = app.request(
        "POST",
        "/api/v4/chat/completions",
        TOKEN,
        Some(create_request("valid Anthropic completion")),
        200,
    );
    assert_eq!(
        completion["data"]["choices"][0]["finish_reason"],
        "end_turn"
    );
    assert_eq!(
        completion["data"]["choices"][0]["message"]["content"],
        "A complete Anthropic response."
    );
    app.request(
        "POST",
        "/api/v4/chat/completions",
        TOKEN,
        Some(create_request("missing Anthropic stop reason")),
        502,
    );
    drop(app);

    let summaries = inspect(
        "task_results.summary_list",
        json!({"user_id": OWNER_ID, "limit": 8}),
    );
    let tasks = summaries["records"].as_array().unwrap();
    assert_eq!(tasks.len(), 7);
    let reopened = ComposedHttp::start(root, storage);
    let mut failures = 0;
    for task in tasks {
        let id = task["task_id"].as_str().unwrap();
        let events = reopened.request(
            "GET",
            &format!("/api/v4/tasks/{id}/events"),
            TOKEN,
            None,
            200,
        );
        let rows = events["data"]["events"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["type"], "start");
        if task["status"] == "error" {
            assert_eq!(rows[1]["type"], "error");
            assert!(!rows[1].to_string().contains(UPSTREAM_PRIVATE));
            failures += 1;
        } else {
            assert_eq!(task["status"], "done");
            assert_eq!(rows[1]["type"], "done");
            assert!(matches!(
                rows[1]["finishReason"].as_str(),
                Some("tool_calls" | "end_turn")
            ));
        }
    }
    assert_eq!(failures, 5);
}

#[test]
fn public_blocking_provider_terminal_evidence_sqlite() {
    let root = unique_test_dir("blocking-terminal-sqlite");
    let storage = root.join("storage.json");
    let sidecar = SqlSidecar::start(&root, &storage);
    exercise_blocking_provider_terminal_evidence(
        &root,
        &storage,
        |op, id, payload| sqlite_fixture_command(&sidecar.backend, op, id, payload),
        |op, payload| {
            let op = &tofu_sql_authority::ops::registry()[op];
            sidecar
                .backend
                .query(
                    |session| (op.handler)(session, payload.as_object().unwrap()),
                    Instant::now() + WATCHDOG,
                )
                .unwrap()
        },
    );
    drop(sidecar);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn public_blocking_provider_terminal_evidence_tofudb() {
    let root = unique_test_dir("blocking-terminal-tofudb");
    let storage = root.join("storage.json");
    let backend = IsolatedTofuDb::open_or_init(root.join("db"));
    backend.write_storage_config(&storage);
    let client = backend.client();
    exercise_blocking_provider_terminal_evidence(
        &root,
        &storage,
        |op, id, payload| {
            client
                .command(op, payload.as_object(), Some(id), None)
                .unwrap();
        },
        |op, payload| client.query(op, payload.as_object(), None, None).unwrap(),
    );
    drop(client);
    backend.shutdown();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn public_async_agent_requires_provider_terminal_evidence() {
    const VALID_OUTPUT: &str = "A valid asynchronous deliverable.";
    const UPSTREAM_PRIVATE: &str = "Private details from the provider";
    let root = unique_test_dir("async-agent-terminal-tofudb");
    let storage = root.join("storage.json");
    let backend = IsolatedTofuDb::open_or_init(root.join("db"));
    backend.write_storage_config(&storage);
    let client = backend.client();
    let credential = json!({
        "owner_user_id": OWNER_ID, "tenant_id": "", "credential_id": "async-terminal-evidence",
        "name": "Asynchronous terminal evidence", "prefix": "tofu_live_",
        "scopes": ["agents:run", "tasks"],
        "secret_hash": format!("{:x}", sha2::Sha256::digest(TOKEN)),
        "rate_limit_rpm": 0, "rate_limit_tpd": 0, "created_at": now_unix_ms() as f64 / 1000.0,
    });
    client
        .command(
            "credential.create",
            credential.as_object(),
            Some("async-terminal-owner"),
            None,
        )
        .unwrap();
    let calls = Arc::new(AtomicU64::new(0));
    let observed = Arc::clone(&calls);
    let provider = MockHttpServer::start(move |mut socket| {
        let request = read_http_post_json(&mut socket);
        observed.fetch_add(1, Ordering::SeqCst);
        let response = match request["messages"][0]["content"].as_str() {
            Some("provider error") => json!({"error": {"message": UPSTREAM_PRIVATE}}),
            Some("unfinished") => json!({"choices": [{"message": {"content": "A fragment."}}]}),
            Some("ready") => json!({
                "choices": [{"message": {"content": VALID_OUTPUT}, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 5, "completion_tokens": 6, "total_tokens": 11},
            }),
            other => panic!("Unexpected asynchronous provider request {other:?}"),
        }
        .to_string();
        write!(
            socket,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{response}",
            response.len()
        )
        .unwrap();
    });
    seed_orchestration_role_model_route(&client, &root.join("data/config"), &provider.base_url());

    let app = ComposedHttp::start(&root, &storage);
    let mut submitted = Vec::new();
    for (message, expected_terminal) in [
        ("provider error", "error"),
        ("unfinished", "error"),
        ("ready", "done"),
    ] {
        let accepted = app.request(
            "POST",
            "/api/v4/agent/run",
            TOKEN,
            Some(json!({
                "model": "off-1", "async": true,
                "messages": [{"role": "user", "content": message}],
            })),
            202,
        );
        let task_id = accepted["data"]["task_id"].as_str().unwrap();
        let path = format!("/api/v4/tasks/{task_id}/events");
        wait_until("async task terminal event", || {
            let events = app.request("GET", &path, TOKEN, None, 200);
            (events["data"]["events"].as_array()?.len() == 2).then_some(())
        });
        submitted.push((path, expected_terminal));
    }
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    drop(app);

    let reopened = ComposedHttp::start(&root, &storage);
    for (path, terminal) in submitted {
        let replay = reopened.request("GET", &path, TOKEN, None, 200);
        assert_eq!(replay["data"]["events"][0]["type"], "start");
        let event = &replay["data"]["events"][1];
        assert_eq!(event["type"], terminal);
        if terminal == "done" {
            assert_eq!(event["content"], VALID_OUTPUT);
        } else {
            assert!(!event.to_string().contains(UPSTREAM_PRIVATE));
        }
    }
    drop(reopened);
    drop(client);
    backend.shutdown();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn public_compat_blocking_requires_provider_terminal_evidence() {
    const PRIVATE_PROVIDER_ERROR: &str = "Private upstream error details";
    const COMPLETE: &str = "The provider completed the request.";
    let root = unique_test_dir("compat-blocking-terminal");
    let storage = root.join("storage.json");
    let backend = IsolatedTofuDb::open_or_init(root.join("db"));
    backend.write_storage_config(&storage);
    let client = backend.client();
    let credential = json!({
        "owner_user_id": OWNER_ID, "tenant_id": "", "credential_id": "compat-blocking-terminal",
        "name": "Compatibility terminal evidence", "prefix": "tofu_live_", "scopes": ["chat"],
        "secret_hash": format!("{:x}", sha2::Sha256::digest(TOKEN)),
        "rate_limit_rpm": 0, "rate_limit_tpd": 0, "created_at": now_unix_ms() as f64 / 1000.0,
    });
    client
        .command(
            "credential.create",
            credential.as_object(),
            Some("compat-terminal-owner"),
            None,
        )
        .unwrap();

    let calls = Arc::new(AtomicU64::new(0));
    let observed = Arc::clone(&calls);
    let provider = MockHttpServer::start(move |mut socket| {
        let request = read_http_post_json(&mut socket);
        assert_eq!(request["stream"], false);
        observed.fetch_add(1, Ordering::SeqCst);
        let response = match request["messages"][0]["content"].as_str() {
            Some("provider error") => json!({"error": {"message": PRIVATE_PROVIDER_ERROR}}),
            Some("invalid JSON") => {
                let body = "{";
                write!(
                    socket,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
                return;
            }
            Some("partial OpenAI") => json!({
                "choices": [{"message": {"content": "A fragment."}, "finish_reason": null}],
            }),
            Some("complete OpenAI") => json!({
                "id": "original-openai", "object": "chat.completion",
                "choices": [{"message": {"role": "assistant", "content": COMPLETE}, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 5, "completion_tokens": 6, "total_tokens": 11},
            }),
            Some("partial Anthropic") => json!({
                "type": "message", "content": [{"type": "text", "text": "A fragment."}], "stop_reason": null,
            }),
            Some("complete Anthropic") => json!({
                "id": "original-anthropic", "type": "message", "role": "assistant",
                "content": [{"type": "text", "text": COMPLETE}], "stop_reason": "end_turn",
                "usage": {"input_tokens": 5, "output_tokens": 6},
            }),
            other => panic!("Unexpected compatibility provider request {other:?}"),
        }
        .to_string();
        write!(
            socket,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{response}",
            response.len()
        )
        .unwrap();
    });
    seed_orchestration_role_model_route(&client, &root.join("data/config"), &provider.base_url());
    let app = ComposedHttp::start(&root, &storage);
    let mut invalid_responses = Vec::new();
    let mut verify = |partial, complete, same_protocol_route: &str, original_id| {
        for (route, error_type) in [
            ("/v1/chat/completions", "upstream_error"),
            ("/v1/messages", "api_error"),
        ] {
            let body = |prompt| {
                json!({
                    "model": "gpt-4.1", "max_tokens": 64, "messages": [{"role": "user", "content": prompt}],
                })
            };
            for prompt in ["provider error", "invalid JSON", partial] {
                let (status, failure) = app.request_receipt(
                    "POST",
                    route,
                    &format!("Authorization: Bearer {TOKEN}"),
                    Some(body(prompt)),
                    &[200, 502],
                );
                if status != 502 || failure["error"]["type"] != error_type {
                    invalid_responses.push((
                        same_protocol_route.to_owned(),
                        route,
                        prompt,
                        status,
                        failure,
                    ));
                } else {
                    assert!(!failure.to_string().contains(PRIVATE_PROVIDER_ERROR));
                }
            }

            let response = app.request("POST", route, TOKEN, Some(body(complete)), 200);
            if route == same_protocol_route {
                assert_eq!(response["id"], original_id);
            }
            if route == "/v1/messages" {
                assert_eq!(response["type"], "message");
                assert_eq!(response["content"][0]["text"], COMPLETE);
                assert_eq!(response["stop_reason"], "end_turn");
            } else {
                assert_eq!(response["object"], "chat.completion");
                assert_eq!(response["choices"][0]["message"]["content"], COMPLETE);
                assert!(matches!(
                    response["choices"][0]["finish_reason"].as_str(),
                    Some("stop" | "end_turn")
                ));
            }
        }
    };
    verify(
        "partial OpenAI",
        "complete OpenAI",
        "/v1/chat/completions",
        "original-openai",
    );

    let owner = json!({"owner_user_id": OWNER_ID, "tenant_id": ""});
    let current = client
        .query("model_routing.get", owner.as_object(), None, None)
        .unwrap();
    let expected = current["revision"].as_u64().unwrap();
    let mut catalog = current["document"].clone();
    catalog["revision"] = json!(expected + 1);
    catalog["connections"][0]["protocol"] = json!("anthropic");
    let change = json!({
        "owner_user_id": OWNER_ID, "tenant_id": "", "expected_revision": expected,
        "document": catalog, "updated_at": 12.0,
    });
    client
        .command(
            "model_routing.commit",
            change.as_object(),
            Some("compat-terminal-anthropic"),
            None,
        )
        .unwrap();
    verify(
        "partial Anthropic",
        "complete Anthropic",
        "/v1/messages",
        "original-anthropic",
    );

    assert_eq!(calls.load(Ordering::SeqCst), 16);
    assert!(
        invalid_responses.is_empty(),
        "Incorrect compatibility responses: {invalid_responses:?}"
    );
    drop(app);
    drop(client);
    backend.shutdown();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn public_compat_sse_requires_provider_terminal_evidence() {
    const PRIVATE: &str = "private provider diagnostic";
    const PARTIAL: &str = "relay before disconnect";
    const OPENAI_PARTIAL: &str = "data: {\"choices\":[{\"delta\":{\"content\":\"relay before disconnect\"},\"finish_reason\":null}]}\n\n";
    const OPENAI_TOOLS: &str = concat!(
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_preserved\",\"type\":\"function\",\"function\":{\"name\":\"lookup\",\"arguments\":\"{}\"}}]},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
        "data: [DONE]\n\n",
    );
    const ANTHROPIC_PARTIAL: &str = concat!(
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"actual-anthropic\"}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"relay before disconnect\"}}\n\n",
    );
    const ANTHROPIC_TOOLS: &str = concat!(
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"actual-anthropic\"}}\n\n",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"call_preserved\",\"name\":\"lookup\",\"input\":{}}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{}\"}}\n\n",
        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"}}\n\n",
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
    );
    let root = unique_test_dir("compat-sse-terminal");
    let storage = root.join("storage.json");
    let backend = IsolatedTofuDb::open_or_init(root.join("db"));
    backend.write_storage_config(&storage);
    let client = backend.client();
    let credential = json!({
        "owner_user_id": OWNER_ID, "tenant_id": "", "credential_id": "compat-sse-terminal",
        "name": "Compatibility streaming terminal evidence", "prefix": "tofu_live_", "scopes": ["chat"],
        "secret_hash": format!("{:x}", sha2::Sha256::digest(TOKEN)),
        "rate_limit_rpm": 0, "rate_limit_tpd": 0, "created_at": now_unix_ms() as f64 / 1000.0,
    });
    client
        .command(
            "credential.create",
            credential.as_object(),
            Some("compat-sse-owner"),
            None,
        )
        .unwrap();

    let disconnects = Arc::new(AtomicU64::new(0));
    let provider_disconnects = Arc::clone(&disconnects);
    let calls = Arc::new(AtomicU64::new(0));
    let provider_calls = Arc::clone(&calls);
    let provider = MockHttpServer::start(move |mut socket| {
        let request = read_http_post_json(&mut socket);
        assert_eq!(request["stream"], true);
        provider_calls.fetch_add(1, Ordering::SeqCst);
        let (dialect, mode) = request["messages"][0]["content"]
            .as_str()
            .unwrap()
            .split_once(' ')
            .unwrap();
        let (partial, terminal) = if dialect == "anthropic" {
            (ANTHROPIC_PARTIAL, ANTHROPIC_TOOLS)
        } else {
            (OPENAI_PARTIAL, OPENAI_TOOLS)
        };
        let failed_body = json!({"error": {"message": PRIVATE}}).to_string();
        let failed_event = if dialect == "anthropic" {
            format!("event: error\ndata: {{\"type\":\"error\",\"error\":{{\"message\":\"{PRIVATE}\"}}}}\n\n")
        } else {
            format!("data: {failed_body}\n\n")
        };
        let (status, body, extra) = match mode {
            "reject" => ("503 Service Unavailable", failed_body.as_str(), 0),
            "cut" => ("200 OK", partial, 0),
            "broken-transport" => ("200 OK", terminal, 512),
            "error-event" => ("200 OK", failed_event.as_str(), 0),
            "tool" => ("200 OK", terminal, 0),
            "disconnect" => ("200 OK", partial, 512),
            other => panic!("Unexpected compatibility streaming request {other:?}"),
        };
        write!(
            socket,
            "HTTP/1.1 {status}\r\nContent-Type: text/event-stream\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
            body.len() + extra
        )
        .unwrap();
        if mode == "disconnect" {
            socket.set_read_timeout(Some(WATCHDOG)).unwrap();
            let mut unexpected = [0];
            let result = socket.read(&mut unexpected);
            if matches!(result, Ok(0))
                || result.is_err_and(|error| error.kind() == std::io::ErrorKind::ConnectionReset)
            {
                provider_disconnects.fetch_add(1, Ordering::SeqCst);
            }
        }
    });
    seed_orchestration_role_model_route(&client, &root.join("data/config"), &provider.base_url());
    let app = ComposedHttp::start(&root, &storage);
    let owner = json!({"owner_user_id": OWNER_ID, "tenant_id": ""});
    let mut incorrect = Vec::new();
    let assert_response = |wrong: &mut Vec<String>, check: bool, label: String, body: &str| {
        if !check {
            wrong.push(format!("{label}: {body}"));
        }
    };
    for (dialect, path) in [
        ("openai", "/v1/chat/completions"),
        ("anthropic", "/v1/messages"),
    ] {
        if dialect == "anthropic" {
            let current = client
                .query("model_routing.get", owner.as_object(), None, None)
                .unwrap();
            let expected = current["revision"].as_u64().unwrap();
            let mut catalog = current["document"].clone();
            catalog["revision"] = json!(expected + 1);
            catalog["connections"][0]["protocol"] = json!("anthropic");
            let change = json!({
                "owner_user_id": OWNER_ID, "tenant_id": "", "expected_revision": expected,
                "document": catalog, "updated_at": 12.0,
            });
            client
                .command(
                    "model_routing.commit",
                    change.as_object(),
                    Some("compat-sse-anthropic"),
                    None,
                )
                .unwrap();
        }
        for mode in ["reject", "cut", "broken-transport", "error-event", "tool"] {
            let request = json!({
                "model": "gpt-4.1", "max_tokens": 64, "stream": true,
                "messages": [{"role": "user", "content": format!("{dialect} {mode}")}],
            });
            if mode == "reject" {
                // No stream is committed until a route accepts the request.
                let failure = app.request("POST", path, TOKEN, Some(request), 502);
                assert_eq!(
                    failure["error"]["type"],
                    if dialect == "openai" {
                        "upstream_error"
                    } else {
                        "api_error"
                    }
                );
                assert!(!failure.to_string().contains(PRIVATE), "{failure}");
                continue;
            }
            let (task_id, mut stream) = open_completion_stream(&app, path, request);
            assert!(task_id.is_none());
            let mut body = String::new();
            stream.read_to_string(&mut body).unwrap();
            let ok = if dialect == "openai" && mode == "tool" {
                body.matches("data: [DONE]").count() == 1
                    && body.contains("call_preserved")
                    && body.contains(r#""finish_reason":"tool_calls""#)
                    && !body.contains(r#""error":"#)
            } else if dialect == "openai" {
                let error = body.find(r#""type":"upstream_error""#);
                let done = body.find("data: [DONE]");
                matches!((error, done), (Some(error), Some(done)) if error < done)
                    && !body.contains(r#""finish_reason":"tool_calls""#)
                    && !body.contains(PRIVATE)
            } else if mode == "tool" {
                body.matches("event: message_start").count() == 1
                    && body.matches("event: message_stop").count() == 1
                    && body.contains("actual-anthropic")
                    && body.contains("event: content_block_start")
                    && body.contains("call_preserved")
                    && body.contains("event: content_block_delta")
                    && body.contains("event: content_block_stop")
                    && body.contains("event: message_delta")
                    && body.contains(r#""stop_reason":"tool_use""#)
                    && !body.contains("event: error")
            } else {
                body.contains("event: error")
                    && body.contains(r#""type":"api_error""#)
                    && !body.contains("event: message_stop")
                    && !body.contains(r#""stop_reason":"tool_use""#)
                    && !body.contains(PRIVATE)
            };
            assert_response(&mut incorrect, ok, format!("{dialect} {mode}"), &body);
        }
    }
    assert!(
        incorrect.is_empty(),
        "Incorrect compatibility SSE frames: {incorrect:?}"
    );

    let request = json!({
        "model": "gpt-4.1", "max_tokens": 64, "stream": true,
        "messages": [{"role": "user", "content": "anthropic disconnect"}],
    });
    let (_, mut stream) = open_completion_stream(&app, "/v1/messages", request);
    let mut line = String::new();
    loop {
        line.clear();
        assert!(stream.read_line(&mut line).unwrap() > 0);
        if line.contains(PARTIAL) {
            break;
        }
    }
    drop(stream);
    wait_until("provider connection dropped after SSE disconnect", || {
        (disconnects.load(Ordering::SeqCst) == 1).then_some(())
    });
    assert_eq!(calls.load(Ordering::SeqCst), 11);

    drop(app);
    drop(client);
    backend.shutdown();
    fs::remove_dir_all(root).unwrap();
}
