//! Resume budgeted discovery through the production server and its selected authority.

use super::*;
use sha2::{Digest, Sha256};
use std::os::unix::fs::MetadataExt;

#[path = "research_discovery_resident.rs"]
mod resident_review;

fn digest(value: &Value) -> String {
    let mut value = value.clone();
    value.sort_all_objects();
    format!("{:x}", Sha256::digest(value.to_string().as_bytes()))
}

#[test]
fn budgeted_discovery_resumes_at_the_pending_publication_stage() {
    verify_budgeted_publication(true, Scenario::Publish);
}

#[test]
#[ignore = "requires TOFUDB_CERTIFICATION_BIN to name the standalone native authority"]
fn native_budgeted_discovery_resumes_at_the_pending_publication_stage() {
    verify_budgeted_publication(false, Scenario::Publish);
}

fn start_native_authority(root: &Path) -> RunningServer {
    let binary = PathBuf::from(
        std::env::var_os("TOFUDB_CERTIFICATION_BIN")
            .expect("absolute path to a standalone tofu-db built with its default features"),
    );
    assert!(binary.is_absolute() && binary.is_file());
    let data = root.join("authority");
    drop(AuthorityDatabase::initialize(&data).unwrap());
    let mut child = Command::new(binary)
        .args(["serve", "--data-dir"])
        .arg(data)
        .args(["--owner-id", "1", "--tenant-id", "1"])
        .env("TOFU_STORAGE_TOKEN", TOKEN)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let (send, received) = mpsc::channel();
    thread::spawn(move || {
        let mut readiness = String::new();
        let _ = BufReader::new(stdout).read_line(&mut readiness);
        let _ = send.send(serde_json::from_str::<Value>(&readiness));
    });
    let mut authority = RunningServer {
        child,
        address: "127.0.0.1:0".parse().unwrap(),
        data_dir: root.to_path_buf(),
        stderr: Arc::new(Mutex::new(String::new())),
    };
    let readiness = received
        .recv_timeout(Duration::from_secs(15))
        .unwrap()
        .unwrap();
    assert_eq!(readiness["type"], "storage.ready", "{readiness}");
    authority
        .address
        .set_port(readiness["port"].as_u64().unwrap().try_into().unwrap());
    authority
}

#[test]
fn legacy_paid_evaluation_without_a_durable_review_receipt_is_not_replayed() {
    verify_budgeted_publication(true, Scenario::OldPaidEvaluation);
}

#[test]
fn sqlite_review_dispatch_preserves_one_shot_send_and_provider_charges() {
    verify_budgeted_publication(true, Scenario::ReviewDispatch);
}

#[test]
#[ignore = "requires TOFUDB_CERTIFICATION_BIN to name the standalone native authority"]
fn native_review_dispatch_preserves_one_shot_send_and_provider_charges() {
    verify_budgeted_publication(false, Scenario::ReviewDispatch);
}

#[test]
fn sqlite_settled_review_publishes_without_another_model_call() {
    verify_budgeted_publication(true, Scenario::ReviewPublish);
}

#[test]
#[ignore = "requires TOFUDB_CERTIFICATION_BIN to name the standalone native authority"]
fn native_settled_review_publishes_without_another_model_call() {
    verify_budgeted_publication(false, Scenario::ReviewPublish);
}

#[derive(Clone, Copy, PartialEq)]
enum Scenario {
    Publish,
    OldPaidEvaluation,
    ReviewDispatch,
    ReviewPublish,
    ResidentReview,
    ResidentUnknownUsage,
    ResidentFirstReview,
}

impl Scenario {
    fn is_review(self) -> bool {
        matches!(
            self,
            Self::ReviewDispatch
                | Self::ReviewPublish
                | Self::ResidentReview
                | Self::ResidentUnknownUsage
                | Self::ResidentFirstReview
        )
    }

    fn runs_worker(self) -> bool {
        matches!(
            self,
            Self::ResidentReview | Self::ResidentUnknownUsage | Self::ResidentFirstReview
        )
    }
}

fn verify_budgeted_publication(sqlite: bool, scenario: Scenario) {
    use tofu_storage_client::{read_connection_file, KnownCredentialRedactor, StorageV2Client};

    let root = scratch(if sqlite {
        "research-discovery-budget-sql"
    } else {
        "research-discovery-budget-native"
    });
    let sidecar = sqlite.then(|| manual_compaction_sql::Sidecar::start(&root));
    let native = (!sqlite).then(|| start_native_authority(&root));
    let connection = if let Some(sidecar) = &sidecar {
        json!({"host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
            "backend":"sqlite","protocol":"storage.v1","ownerId":1})
    } else {
        json!({"host":"127.0.0.1","port":native.as_ref().unwrap().address.port(),
            "token":TOKEN,"tenantId":1,"ownerId":1})
    };
    let config = root.join("research-storage.json");
    std::fs::write(&config, connection.to_string()).unwrap();
    let storage = StorageV2Client::new(read_connection_file(&config).unwrap()).unwrap();
    storage.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
    let server = start_server_at_connection(root.clone(), connection, |_, command| {
        command
            .env("TOFU_PROCESS_ROLE", "api")
            .env_remove("TOFU_PROJECT_PATH");
    });
    let put = |namespace, key: &str, value| {
        let payload =
            json!({"namespace":namespace,"key":key,"user_id":1,"value":value,"expected_version":0});
        let command = format!("{namespace}:{key}");
        if let Some(sidecar) = &sidecar {
            sidecar.seed("record.put", payload, &command);
        } else {
            storage
                .command("record.put", payload.as_object(), Some(&command), None)
                .unwrap();
        }
    };
    let get = |namespace, key: &str| {
        let payload = json!({"namespace":namespace,"key":key,"user_id":1});
        storage
            .query("record.get", payload.as_object(), None, None)
            .unwrap()
    };
    let task = "research_budgeted_fixture";
    let run_key = format!("1:{task}");
    let identity = json!({"created_at":10,"direction":"Synthetic corpus comparison","lang":"en",
        "request":{"model":"fixture"},"task_id":task});
    let max_tokens = if scenario.runs_worker() { 10_000 } else { 100 };
    let budget = json!({"schema_version":1,"owner_user_id":1,"task_id":task,
        "source_identity_sha256":digest(&identity),
        "execution_limits":{"max_tokens":max_tokens,"max_tool_calls":null,"deadline":null}});
    let binding_digest = digest(&budget);
    let key_tail = format!("{:x}", Sha256::digest(task.as_bytes()));
    let budget_key = format!("1:{key_tail}");
    let mut record = identity.clone();
    record["schema_version"] = json!(1);
    record["status"] = json!("running");
    record["updated_at"] = json!(11);
    record["checkpoint"] = json!({"version":1,"stages":{}});
    if scenario.is_review() {
        record["research_progress"] = json!({"schema_version":1,"run_id":task,
            "stage":"ideate","activity":"stage_done"});
        let judges = if scenario == Scenario::ResidentFirstReview {
            1
        } else {
            2
        };
        record["checkpoint"]["evaluation_plan_v1"] = json!({
            "model":"fixture","primary_judges":judges,"budget_binding_digest":binding_digest,
            "previous_attempt_ordinal":3
        });
    }
    for (name, version, contract, artifact) in [
        (
            "harvest",
            "",
            "4abc21ca2565e76363d51ea7f8ed250fc0dfaad7725aee61aab2c52b9e04e090",
            json!({"arxiv_ids":["2210.00001"],"harvested":1,"usage":{"total_tokens":7}}),
        ),
        (
            "survey",
            "comparison-matrix-v2",
            "cfde6c54c3300102fad97c6692451b755abae01fa83d711d8ee8055507bde293",
            json!({"open_gaps":{},"survey_md":"Recovered survey","usage":{"total_tokens":8}}),
        ),
        (
            "ideate",
            "causal-mechanism-v2",
            "dda6f4b361ec5555fca218fd0444b7e1a55d12aae2748ea337006b8464543437",
            json!({"accepted":[],"rejected":[],"usage":{"total_tokens":5}}),
        ),
        (
            "evaluate",
            "cross-stage-revision-v2",
            "dcdfc185aab4c12d927901d819fc264dc0ed4a4a36afb68f46f5e007c507d363",
            json!({"review_usage":{"total_tokens":3},"research_cycle":{"status":"done"}}),
        ),
    ] {
        if scenario == Scenario::Publish || name != "evaluate" {
            let mut artifact = artifact;
            if (scenario == Scenario::ReviewPublish || scenario.runs_worker()) && name == "ideate" {
                artifact["accepted"] = json!([{"idea":"Compare both controlled methods"}]);
            }
            record["checkpoint"]["stages"][name] = json!({"ok":true,"checkpoint_version":version,
                "checkpoint_contract":contract,"artifact":artifact});
        }
    }
    put("research.runs.v1", &run_key, record);
    put(
        "research.model_budget_bindings.v1",
        &budget_key,
        budget.clone(),
    );

    let mut old = Command::new("sleep").arg("30").spawn().unwrap();
    let pid = old.id();
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let started = stat
        .rsplit_once(')')
        .unwrap()
        .1
        .split_whitespace()
        .nth(19)
        .unwrap();
    let namespace = std::fs::metadata("/proc/self/ns/pid").unwrap().ino();
    let host = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap();
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap();
    let process = json!({"host":host.trim(),"boot":boot.trim(),"pid":pid,
        "pid_namespace":namespace.to_string(),"started":started});
    put(
        "research.discovery_execution_owners.v1",
        &budget_key,
        json!({"schema_version":1,"binding_sha256":binding_digest,
            "nonce":"11111111111111111111111111111111","process":process,"replay_allowed":false}),
    );

    let mut consumed = 0;
    let mut final_receipt = None;
    for (ordinal, tokens) in [(1, 7), (2, 8), (3, 5), (4, 3)] {
        if ordinal == 4 && scenario.is_review() {
            break;
        }
        for phase in ["dispatch_intent", "settled"] {
            let settled = phase == "settled";
            if settled {
                consumed += tokens;
            }
            let key_phase = if settled { "terminal" } else { phase };
            let key = format!("1:{key_tail}-{ordinal:020}-{key_phase}");
            let value = json!({"schema_version":1,"binding_sha256":binding_digest,
                    "producer_id":"22222222222222222222222222222222","attempt_ordinal":ordinal,
                    "attempt_task_id":format!("research-attempt-{ordinal}"),"phase":phase,
                    "usage_complete":settled,"reserved_tokens":10,
                    "reported_tokens":if settled {tokens} else {0},"account_observed_tokens":consumed});
            if ordinal == 4 && settled {
                final_receipt = Some((key, value));
            } else {
                put("research.physical_model_attempts.v1", &key, value);
            }
        }
    }

    let path = format!("/api/v4/research/records/{task}/resume");
    let resume = || request_with_body(server.address, "POST", &path, None, "{}");
    let before = get("research.runs.v1", &run_key);
    if scenario.runs_worker() {
        old.kill().unwrap();
        old.wait().unwrap();
        resident_review::verify(
            &root,
            &server,
            &config,
            &storage,
            &before,
            &binding_digest,
            task,
            scenario == Scenario::ResidentUnknownUsage,
        );
        return;
    }
    if scenario == Scenario::ReviewPublish {
        use tofu_research::research::evaluation_resume::{
            FrozenReviewPolicy, InitialReview, JudgeEvidence, JudgeReceipt, ReviewProgress,
        };
        use tofu_research::research::quality_eval::EVALUATION_AXES;

        let review = InitialReview::prepare(
            &before["value"],
            FrozenReviewPolicy {
                model: "fixture".into(),
                primary_judges: 2,
                budget_binding_digest: binding_digest,
                previous_attempt_ordinal: 3,
            },
        )
        .unwrap();
        let status = resume();
        assert!(status.starts_with("HTTP/1.1 501"), "{status}");
        old.kill().unwrap();
        old.wait().unwrap();
        let scores = Value::Object(
            EVALUATION_AXES
                .into_iter()
                .map(|axis| (axis.to_owned(), json!(4.0)))
                .collect(),
        );
        let mut receipts = Vec::new();
        let send = |id: &str, version, transition| {
            let payload = json!({"namespace":"research.runs.v1","key":run_key,
            "expected_version":"research-review-dispatch/v1","research_review":{
                "version":version,"producer_id":"33333333333333333333333333333333","transition":transition
            }});
            storage
                .command("record.put", payload.as_object(), Some(id), None)
                .unwrap()
        };
        for (slot, tokens) in [(1_u8, 7_u64), (2, 5)] {
            let ReviewProgress::Invoke(request) = review.progress(&receipts).unwrap() else {
                panic!("only the next missing slot should be invoked");
            };
            assert_eq!(request.slot, slot);
            let nonce = format!("{slot:032x}");
            let version = 2 * u64::from(slot) - 1;
            let ack = send(
                &format!("reserve-{slot}"),
                version,
                json!({"reserve":{
                    "slot":slot,"request_digest":request.request_digest,"nonce":nonce,"reserved_tokens":30
                }}),
            );
            assert_eq!(ack["attempt_ordinal"], 3 + u64::from(slot));
            let pending = resume();
            assert!(pending.starts_with("HTTP/1.1 501"), "{pending}");
            let response = json!({"scores":scores,"worth_following_up":true,"confidence":0.8});
            let usage = json!({"calls":1,"prompt_tokens":tokens-1,"completion_tokens":1,"total_tokens":tokens});
            send(
                &format!("settle-{slot}"),
                version + 1,
                json!({"settle":{
                    "slot":slot,"request_digest":request.request_digest,"nonce":nonce,
                    "attempt_ordinal":ack["attempt_ordinal"],"model":"fixture",
                    "response":response.to_string(),"usage":usage,
                }}),
            );
            receipts.push(JudgeEvidence::Settled(JudgeReceipt {
                slot,
                request_digest: request.request_digest,
                attempt_ordinal: 3 + u64::from(slot),
                model: "fixture".into(),
                usage,
                response,
            }));
        }
        let done = resume();
        assert!(
            done.starts_with("HTTP/1.1 200") && done.contains("\"deduped\":false"),
            "{done}"
        );
        let saved = get("research.runs.v1", &run_key);
        assert_eq!(saved["value"]["status"], "done");
        assert_eq!(
            saved["value"]["result"]["usage"]["total"]["total_tokens"],
            32
        );
        assert_eq!(
            saved["value"]["checkpoint"]["stages"]["evaluate"]["artifact"]["review_usage"]
                ["total_tokens"],
            12
        );
        assert_eq!(
            saved["value"]["checkpoint"]["stages"]["publish"]["artifact"]["confirmed"],
            true
        );
        let detail = super::get(server.address, &format!("/api/v4/research/records/{task}"));
        assert!(
            detail.starts_with("HTTP/1.1 200") && !detail.contains("review_dispatch_v1"),
            "{detail}"
        );
        let list = super::get(server.address, "/api/v4/research/records?limit=1");
        assert!(
            list.starts_with("HTTP/1.1 200") && list.contains(task),
            "{list}"
        );
        let repeated = resume();
        assert!(
            repeated.starts_with("HTTP/1.1 200") && repeated.contains("\"deduped\":true"),
            "{repeated}"
        );
        assert_eq!(get("research.runs.v1", &run_key), saved);
        return;
    }
    if scenario == Scenario::ReviewDispatch {
        let dispatch = |client: &StorageV2Client,
                        key: &str,
                        id: &str,
                        version: u64,
                        transition: Value| {
            let payload = json!({"namespace":"research.runs.v1","key":key,"user_id":1,
            "expected_version":"research-review-dispatch/v1","research_review":{
                "version":version,"producer_id":"33333333333333333333333333333333","transition":transition
            }});
            client.command("record.put", payload.as_object(), Some(id), None)
        };
        let command =
            |key, id, version, transition| dispatch(&storage, key, id, version, transition);
        let nonce = "44444444444444444444444444444444";
        let request = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let reserve = |slot, reserved_tokens| {
            json!({"reserve":{
                "slot":slot,"request_digest":request,"nonce":nonce,"reserved_tokens":reserved_tokens
            }})
        };
        let foreign_key = format!("2:{task}");
        assert!(command(&foreign_key, "cross-owner", 1, reserve(1, 20)).is_err());
        assert!(command(&run_key, "old-alive", 1, reserve(1, 20)).is_err());
        assert_eq!(get("research.runs.v1", &run_key), before);
        old.kill().unwrap();
        old.wait().unwrap();
        assert!(command(&run_key, "over-budget", 1, reserve(1, 81)).is_err());
        let journal = |phase: &str| {
            let key = format!("1:{key_tail}-{:020}-{phase}", 4);
            if let Some(sidecar) = &sidecar {
                sidecar.query_fixture(
                    "record.get",
                    json!({
                        "namespace":"research.physical_model_attempts.v1","key":key,"user_id":1
                    }),
                )
            } else {
                get("research.physical_model_attempts.v1", &key)
            }
        };

        if let Some(sidecar) = &sidecar {
            sidecar.execute_fixture_sql("CREATE TRIGGER fail_review_state BEFORE UPDATE ON storage_records
                WHEN NEW.namespace='research.runs.v1' BEGIN SELECT RAISE(ABORT, 'forced review state failure'); END");
            assert!(command(&run_key, "injected-partial-write", 1, reserve(1, 20)).is_err());
            assert_eq!(get("research.runs.v1", &run_key), before);
            assert!(journal("dispatch_intent").is_null());
            sidecar.execute_fixture_sql("DROP TRIGGER fail_review_state");
        }
        let contender = StorageV2Client::new(read_connection_file(&config).unwrap()).unwrap();
        contender.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
        let results = {
            let barrier = std::sync::Barrier::new(2);
            let compete = |client, id| {
                barrier.wait();
                dispatch(client, &run_key, id, 1, reserve(1, 20))
            };
            let (first, second) = thread::scope(|s| {
                let first = s.spawn(|| compete(&storage, "first-reserve"));
                let second = compete(&contender, "concurrent-reserve");
                (first.join().unwrap(), second)
            });
            [first, second]
        };
        let accepted: Vec<_> = results.into_iter().filter_map(Result::ok).collect();
        assert_eq!(
            accepted.len(),
            1,
            "concurrent requests granted two send leases"
        );
        let admitted = accepted.into_iter().next().unwrap();
        assert_eq!(
            admitted,
            json!({"version":2,"changed":true,"attempt_ordinal":4})
        );
        let pending = get("research.runs.v1", &run_key);
        assert_eq!(
            pending["value"]["checkpoint"]["review_dispatch_v1"]["pending"]["attempt_ordinal"],
            4
        );
        assert!(command(&run_key, "stale-cas", 1, reserve(1, 20)).is_err());
        assert!(command(&run_key, "current-replay", 2, reserve(1, 20)).is_err());
        assert_eq!(get("research.runs.v1", &run_key), pending);

        let settle = |nonce, prompt, completion, total| {
            json!({"settle":{
                "slot":1,"request_digest":request,"nonce":nonce,"attempt_ordinal":4,"model":"fixture",
                "response":"provider actually charged for a malformed rubric",
                "usage":{"prompt_tokens":prompt,"completion_tokens":completion,"total_tokens":total}
            }})
        };
        assert!(command(&run_key, "wrong-nonce", 2, settle("other", 5, 4, 9)).is_err());
        assert!(command(&run_key, "bad-meter", 2, settle(nonce, 5, 4, 10)).is_err());
        assert_eq!(get("research.runs.v1", &run_key), pending);
        let settled = command(&run_key, "settle", 2, settle(nonce, 19, 6, 25)).unwrap();
        assert_eq!(
            settled,
            json!({"version":3,"changed":true,"attempt_ordinal":4})
        );
        let saved = get("research.runs.v1", &run_key);
        assert_eq!(
            saved["value"]["checkpoint"]["review_dispatch_v1"]["consumed_tokens"],
            45
        );
        assert!(saved["value"]["checkpoint"]["review_dispatch_v1"]["pending"].is_null());
        assert_eq!(
            saved["value"]["checkpoint"]["review_dispatch_v1"]["settled"][0]["receipt"]["response"],
            "provider actually charged for a malformed rubric"
        );
        assert_eq!(
            command(&run_key, "settled-replay", 3, settle(nonce, 19, 6, 25)).unwrap(),
            json!({"version":3,"changed":false})
        );
        assert!(command(&run_key, "settled-slot", 3, reserve(1, 20)).is_err());
        assert!(command(&run_key, "charged-budget", 3, reserve(2, 56)).is_err());
        assert_eq!(get("research.runs.v1", &run_key), saved);
        let intent = journal("dispatch_intent");
        let terminal = journal("terminal");
        assert_eq!(intent["version"], 1);
        assert_eq!(intent["value"]["reserved_tokens"], 20);
        assert_eq!(intent["value"]["account_observed_tokens"], 20);
        assert_eq!(terminal["version"], 1);
        assert_eq!(terminal["value"]["reported_tokens"], 25);
        assert_eq!(terminal["value"]["account_observed_tokens"], 45);
        return;
    }
    if scenario == Scenario::OldPaidEvaluation {
        old.kill().unwrap();
        old.wait().unwrap();
        let (key, value) = final_receipt.unwrap();
        put("research.physical_model_attempts.v1", &key, value);
        let response = resume();
        assert!(
            response.starts_with("HTTP/1.1 501")
                && response.contains("research_resume_runtime_required"),
            "{response}"
        );
        assert_eq!(get("research.runs.v1", &run_key), before);
        return;
    }
    let alive = resume();
    old.kill().unwrap();
    old.wait().unwrap();
    assert!(alive.starts_with("HTTP/1.1 409"), "{alive}");
    assert_eq!(get("research.runs.v1", &run_key), before);
    let unconfirmed = resume();
    assert!(unconfirmed.starts_with("HTTP/1.1 409"), "{unconfirmed}");
    assert_eq!(get("research.runs.v1", &run_key), before);
    let (key, value) = final_receipt.unwrap();
    put("research.physical_model_attempts.v1", &key, value);
    let first = resume();
    assert!(first.starts_with("HTTP/1.1 200"), "{first}");
    assert!(first.contains("\"deduped\":false"), "{first}");
    let saved = get("research.runs.v1", &run_key);
    assert_eq!(
        saved["value"]["checkpoint"]["stages"]["publish"]["artifact"]["confirmed"],
        true
    );
    assert_eq!(
        saved["value"]["result"]["usage"]["total"]["total_tokens"],
        23
    );
    assert_eq!(saved["value"]["status"], "done");
    let detail = super::get(server.address, &format!("/api/v4/research/records/{task}"));
    assert!(
        detail.starts_with("HTTP/1.1 200") && detail.contains("Recovered survey"),
        "{detail}"
    );
    let list = super::get(server.address, "/api/v4/research/records?limit=1");
    assert!(
        list.starts_with("HTTP/1.1 200") && list.contains(task) && list.contains("\"total\":1"),
        "{list}"
    );
    if sqlite {
        let namespace = "research.run_index.v1";
        for payload in [
            json!({"namespace":namespace,"prefix":"2:","limit":1}),
            json!({"namespace":namespace,"prefix":"1:","after_key":"2:9999999999989:other","limit":1}),
            json!({"namespace":namespace,"prefix":"1:","tenant_id":"other","limit":1}),
        ] {
            let error = storage
                .query("record.list", payload.as_object(), None, None)
                .unwrap_err();
            assert_eq!(error.code, "database_forbidden");
        }
    }
    assert_eq!(
        get("research.model_budget_bindings.v1", &budget_key)["value"],
        budget
    );
    let replay = resume();
    assert!(
        replay.starts_with("HTTP/1.1 200") && replay.contains("\"deduped\":true"),
        "{replay}"
    );
    assert_eq!(get("research.runs.v1", &run_key), saved);
}
