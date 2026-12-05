//! Exercise the authenticated Research resume route with a real resident worker.

use super::*;
use serde_json::Map;
use tofu_research::research::evaluation_resume::{retained_review_progress, ReviewProgress};
use tofu_research::research::quality_eval::EVALUATION_AXES;
use tofu_storage_client::StorageV2Client;

#[test]
fn sqlite_resident_dispatches_only_the_missing_review() {
    verify_budgeted_publication(true, Scenario::ResidentReview);
}

#[test]
#[ignore = "requires TOFUDB_CERTIFICATION_BIN to name the standalone native authority"]
fn native_resident_dispatches_only_the_missing_review() {
    verify_budgeted_publication(false, Scenario::ResidentReview);
}

#[test]
fn sqlite_resident_holds_a_model_response_with_missing_usage() {
    verify_budgeted_publication(true, Scenario::ResidentUnknownUsage);
}

#[test]
fn sqlite_resident_dispatches_the_first_review_from_a_frozen_plan() {
    verify_budgeted_publication(true, Scenario::ResidentFirstReview);
}

#[test]
#[ignore = "requires TOFUDB_CERTIFICATION_BIN to name the standalone native authority"]
fn native_resident_dispatches_the_first_review_from_a_frozen_plan() {
    verify_budgeted_publication(false, Scenario::ResidentFirstReview);
}

#[test]
#[ignore = "requires TOFUDB_CERTIFICATION_BIN to name the standalone native authority"]
fn native_resident_holds_a_model_response_with_missing_usage() {
    verify_budgeted_publication(false, Scenario::ResidentUnknownUsage);
}

pub(super) fn verify(
    root: &Path,
    server: &RunningServer,
    config: &Path,
    storage: &StorageV2Client,
    before: &Value,
    binding: &str,
    task: &str,
    missing_usage: bool,
) {
    let ReviewProgress::Invoke(first) = retained_review_progress(&before["value"]).unwrap() else {
        panic!("expected a new review plan");
    };
    assert_eq!(first.slot, 1);
    assert_eq!(
        before["value"]["checkpoint"]["evaluation_plan_v1"]["budget_binding_digest"],
        binding
    );
    let run_key = format!("1:{task}");
    let nonce = "44444444444444444444444444444444";
    let scores: Map<String, Value> = EVALUATION_AXES
        .into_iter()
        .map(|axis| (axis.to_owned(), json!(4.0)))
        .collect();
    let judgement = json!({"scores":scores,"worth_following_up":true,"confidence":0.8});
    let journal = |version, transition, command| {
        let payload = json!({"namespace":"research.runs.v1","key":run_key,
        "expected_version":"research-review-dispatch/v1","research_review":{
            "version":version,"producer_id":"33333333333333333333333333333333","transition":transition
        }});
        storage
            .command("record.put", payload.as_object(), Some(command), None)
            .unwrap()
    };
    let judges = before["value"]["checkpoint"]["evaluation_plan_v1"]["primary_judges"]
        .as_u64()
        .unwrap();
    let retained_tokens = if judges == 2 {
        let reserved = journal(
            1,
            json!({"reserve":{
                "slot":1,"request_digest":first.request_digest,"nonce":nonce,"reserved_tokens":30
            }}),
            "fixture-first-review-reserve",
        );
        journal(
            2,
            json!({"settle":{
                "slot":1,"request_digest":first.request_digest,"nonce":nonce,
                "attempt_ordinal":reserved["attempt_ordinal"],"model":"fixture",
                "response":judgement,"usage":{"calls":1,"prompt_tokens":6,"completion_tokens":1,"total_tokens":7}
            }}),
            "fixture-first-review-settle",
        );

        7
    } else {
        0
    };

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let provider = listener.try_clone().unwrap();
    let (seen, received) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    let response_thread = thread::spawn(move || {
        let (socket, _) = provider.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut reader = BufReader::new(socket);
        let mut size = 0;
        for line in reader.by_ref().lines() {
            let line = line.unwrap();
            if line.is_empty() {
                break;
            }
            if let Some(length) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                size = length.trim().parse::<usize>().unwrap();
            }
        }
        let mut payload = vec![0; size];
        reader.read_exact(&mut payload).unwrap();
        let request: Value = serde_json::from_slice(&payload).unwrap();
        seen.send(request).unwrap();
        wait.recv_timeout(Duration::from_secs(20)).unwrap();
        let end = json!({"choices":[{"index":0,"delta":{"content":judgement.to_string()},"finish_reason":"stop"}]});
        let usage = if missing_usage {
            json!({"choices":[],"usage":{"prompt_tokens":4,"completion_tokens":1}})
        } else {
            json!({"choices":[],"usage":{"prompt_tokens":4,"completion_tokens":1,"total_tokens":5}})
        };
        let stream = format!("data: {end}\n\ndata: {usage}\n\ndata: [DONE]\n\n");
        write!(reader.get_mut(), "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{stream}", stream.len()).unwrap();
    });

    std::fs::copy(config, root.join("resident-storage.json")).unwrap();
    let state = root.join("data/execution-service.json");
    let log = root.join("review-resident.stderr");
    let path = format!("/api/v4/research/records/{task}/resume");
    let resume = || request_with_body(server.address, "POST", &path, None, "{}");
    let unavailable = resume();
    assert!(
        unavailable.starts_with("HTTP/1.1 503")
            && unavailable.contains("research_review_runtime_unavailable"),
        "{unavailable}"
    );
    let mut worker = RunningServer {
        child: Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "checkpoint_continue::resident_child",
                "--nocapture",
            ])
            .env("TOFU_CHECKPOINT_FIXTURE", root)
            .env("TOFU_CHECKPOINT_MOCK", format!("http://{address}"))
            .env("TOFU_TEST_GUIDANCE_STATE", &state)
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&log).unwrap())
            .spawn()
            .unwrap(),
        address,
        data_dir: root.to_owned(),
        stderr: Arc::new(Mutex::new(String::new())),
    };
    let deadline = Instant::now() + Duration::from_secs(20);
    while !state.exists() {
        assert!(
            Instant::now() < deadline && worker.child.try_wait().unwrap().is_none(),
            "{}",
            std::fs::read_to_string(&log).unwrap()
        );
        thread::sleep(Duration::from_millis(20));
    }
    let queued = loop {
        let response = resume();
        if !response.starts_with("HTTP/1.1 503")
            || !response.contains("research_review_runtime_unavailable")
            || Instant::now() >= deadline
        {
            break response;
        }
        thread::sleep(Duration::from_millis(20));
    };
    assert!(queued.starts_with("HTTP/1.1 202"), "{queued}");
    let request = received
        .recv_timeout(Duration::from_secs(15))
        .unwrap_or_else(|error| panic!("{error}: {}", std::fs::read_to_string(&log).unwrap()));
    assert_eq!(request["model"], "fixture");
    assert_eq!(request["stream_options"]["include_usage"], true);
    assert!(request["tools"].is_null());
    let lookup = || {
        let payload = json!({"namespace":"research.runs.v1","key":run_key});
        storage
            .query("record.get", payload.as_object(), None, None)
            .unwrap()
    };
    let pending = lookup();
    assert_eq!(
        pending["value"]["checkpoint"]["review_dispatch_v1"]["pending"]["request"]["slot"],
        judges
    );
    assert_eq!(
        pending["value"]["checkpoint"]["review_dispatch_v1"]["consumed_tokens"],
        20 + retained_tokens
    );
    let repeated = resume();
    assert!(
        repeated.starts_with("HTTP/1.1 202") && repeated.contains("\"deduped\":true"),
        "{repeated}"
    );
    release.send(()).unwrap();
    response_thread.join().unwrap();

    let deadline = Instant::now() + Duration::from_secs(20);
    let source_version = if judges == 1 { 1 } else { 3 };
    let job = json!({"user_id":1,"task_id":format!("research-review:1:{task}:{source_version}")});
    let terminal = if missing_usage { "failed" } else { "succeeded" };
    loop {
        let stored = storage
            .query("worker_job.get", job.as_object(), None, None)
            .unwrap();
        if stored["status"] == terminal {
            if missing_usage {
                assert_eq!(stored["error"]["code"], "research_review_usage_unconfirmed");
            }
            break;
        }
        assert!(
            Instant::now() < deadline,
            "{stored}: {}",
            std::fs::read_to_string(&log).unwrap()
        );
        thread::sleep(Duration::from_millis(20));
    }
    if missing_usage {
        assert_eq!(lookup(), pending);
        let repeated = resume();
        assert!(repeated.starts_with("HTTP/1.1 409"), "{repeated}");
    } else {
        let saved = lookup();
        let status = if judges == 1 { "degraded" } else { "done" };
        assert_eq!(saved["value"]["status"], status);
        assert_eq!(
            saved["value"]["result"]["usage"]["total"]["total_tokens"],
            25 + retained_tokens
        );
        assert_eq!(
            saved["value"]["checkpoint"]["stages"]["publish"]["artifact"]["confirmed"],
            true
        );
        assert_eq!(
            saved["value"]["checkpoint"]["review_dispatch_v1"]["settled"]
                .as_array()
                .unwrap()
                .len() as u64,
            judges
        );
        let acknowledged = resume();
        assert!(
            acknowledged.starts_with("HTTP/1.1 200") && acknowledged.contains("\"deduped\":true"),
            "{acknowledged}"
        );
    }
    listener.set_nonblocking(true).unwrap();
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}
