//! Exercise produce_research via a public Turn, the resident worker and both stores.

use super::*;
use sha2::{Digest, Sha256};
use tofu_research::research::survey::MAP_BATCH_MAX_ITEMS;
use tofu_storage_client::{read_connection_file, KnownCredentialRedactor, StorageV2Client};

const SEEDS: [&str; 3] = ["2210.00001", "2210.00002", "2210.00003"];

#[test]
fn sqlite_public_produce_research_creates_and_harvests_a_frozen_run() {
    verify(true, None);
}

#[test]
fn native_public_produce_research_creates_and_harvests_a_frozen_run() {
    verify(false, None);
}

#[derive(Clone, Copy)]
enum SurveyFixture {
    Complete,
    MissingUsage,
    SettlementFault,
    Synthesis,
    SynthesisMissingUsage,
    SynthesisSettlementFault,
    SecondMap,
    SecondMapMissingUsage,
    SecondMapSettlementFault,
    Reduce,
    ReduceMissingUsage,
    ReduceSettlementFault,
    RemainingReduce,
    RemainingReduceMissingUsage,
    RemainingReduceSettlementFault,
    MultiSynthesis,
    MultiSynthesisMissingUsage,
    MultiSynthesisSettlementFault,
    DirectMultiSynthesis,
    MapProbeFailure,
    QueuedMapWithoutResident,
}

impl SurveyFixture {
    fn reduce(self) -> bool {
        self.remaining_reduce()
            || matches!(
                self,
                Self::Reduce | Self::ReduceMissingUsage | Self::ReduceSettlementFault
            )
    }

    fn remaining_reduce(self) -> bool {
        matches!(
            self,
            Self::RemainingReduce
                | Self::RemainingReduceMissingUsage
                | Self::RemainingReduceSettlementFault
                | Self::MultiSynthesis
                | Self::MultiSynthesisMissingUsage
                | Self::MultiSynthesisSettlementFault
        )
    }

    fn second_map(self) -> bool {
        matches!(
            self,
            Self::SecondMap
                | Self::SecondMapMissingUsage
                | Self::SecondMapSettlementFault
                | Self::DirectMultiSynthesis
                | Self::MapProbeFailure
                | Self::QueuedMapWithoutResident
        )
    }

    fn synthesis(self) -> bool {
        matches!(
            self,
            Self::Synthesis | Self::SynthesisMissingUsage | Self::SynthesisSettlementFault
        )
    }
}

#[test]
fn sqlite_survey_map_settles_the_first_batch_without_replaying_it() {
    verify(true, Some(SurveyFixture::Complete));
}

#[test]
fn native_survey_map_settles_the_first_batch_without_replaying_it() {
    verify(false, Some(SurveyFixture::Complete));
}

#[test]
fn sqlite_survey_map_preserves_an_unconfirmed_charge_without_replaying_it() {
    verify(true, Some(SurveyFixture::MissingUsage));
}

#[test]
fn native_survey_map_preserves_an_unconfirmed_charge_without_replaying_it() {
    verify(false, Some(SurveyFixture::MissingUsage));
}

#[test]
fn sqlite_survey_map_rolls_back_a_partial_settlement() {
    verify(true, Some(SurveyFixture::SettlementFault));
}

#[test]
fn sqlite_survey_synthesis_runs_from_a_settled_complete_map() {
    verify(true, Some(SurveyFixture::Synthesis));
}

#[test]
fn native_survey_synthesis_runs_from_a_settled_complete_map() {
    verify(false, Some(SurveyFixture::Synthesis));
}

#[test]
fn sqlite_survey_synthesis_preserves_an_unconfirmed_charge() {
    verify(true, Some(SurveyFixture::SynthesisMissingUsage));
}

#[test]
fn native_survey_synthesis_preserves_an_unconfirmed_charge() {
    verify(false, Some(SurveyFixture::SynthesisMissingUsage));
}

#[test]
fn sqlite_survey_synthesis_rolls_back_a_partial_settlement() {
    verify(true, Some(SurveyFixture::SynthesisSettlementFault));
}

#[test]
fn sqlite_survey_dispatches_the_next_frozen_batch_after_map_settlement() {
    verify(true, Some(SurveyFixture::SecondMap));
}

#[test]
fn native_survey_dispatches_the_next_frozen_batch_after_map_settlement() {
    verify(false, Some(SurveyFixture::SecondMap));
}

#[test]
fn sqlite_survey_holds_an_unconfirmed_second_batch_without_replay() {
    verify(true, Some(SurveyFixture::SecondMapMissingUsage));
}

#[test]
fn native_survey_holds_an_unconfirmed_second_batch_without_replay() {
    verify(false, Some(SurveyFixture::SecondMapMissingUsage));
}

#[test]
fn sqlite_survey_rolls_back_a_partial_second_map_settlement() {
    verify(true, Some(SurveyFixture::SecondMapSettlementFault));
}

#[test]
fn sqlite_survey_reduces_a_fully_settled_oversized_map_prefix() {
    verify(true, Some(SurveyFixture::Reduce));
}

#[test]
fn native_survey_reduces_a_fully_settled_oversized_map_prefix() {
    verify(false, Some(SurveyFixture::Reduce));
}

#[test]
fn sqlite_survey_holds_unconfirmed_reduce_usage_without_replay() {
    verify(true, Some(SurveyFixture::ReduceMissingUsage));
}

#[test]
fn native_survey_holds_unconfirmed_reduce_usage_without_replay() {
    verify(false, Some(SurveyFixture::ReduceMissingUsage));
}

#[test]
fn sqlite_survey_rolls_back_a_partial_reduce_settlement() {
    verify(true, Some(SurveyFixture::ReduceSettlementFault));
}

#[test]
fn sqlite_survey_continues_to_the_next_reduction_group() {
    verify(true, Some(SurveyFixture::RemainingReduce));
}

#[test]
fn native_survey_continues_to_the_next_reduction_group() {
    verify(false, Some(SurveyFixture::RemainingReduce));
}

#[test]
fn sqlite_survey_holds_unconfirmed_usage_from_a_remaining_group() {
    verify(true, Some(SurveyFixture::RemainingReduceMissingUsage));
}

#[test]
fn native_survey_holds_unconfirmed_usage_from_a_remaining_group() {
    verify(false, Some(SurveyFixture::RemainingReduceMissingUsage));
}

#[test]
fn sqlite_survey_rolls_back_a_remaining_group_settlement() {
    verify(true, Some(SurveyFixture::RemainingReduceSettlementFault));
}

#[test]
fn sqlite_survey_synthesizes_from_the_complete_reduction_level() {
    verify(true, Some(SurveyFixture::MultiSynthesis));
}

#[test]
fn native_survey_synthesizes_from_the_complete_reduction_level() {
    verify(false, Some(SurveyFixture::MultiSynthesis));
}

#[test]
fn sqlite_survey_holds_unconfirmed_multi_map_synthesis_without_replay() {
    verify(true, Some(SurveyFixture::MultiSynthesisMissingUsage));
}

#[test]
fn native_survey_holds_unconfirmed_multi_map_synthesis_without_replay() {
    verify(false, Some(SurveyFixture::MultiSynthesisMissingUsage));
}

#[test]
fn sqlite_survey_rolls_back_partial_multi_map_synthesis() {
    verify(true, Some(SurveyFixture::MultiSynthesisSettlementFault));
}

#[test]
fn sqlite_survey_synthesizes_fit_multi_map_without_reduction() {
    verify(true, Some(SurveyFixture::DirectMultiSynthesis));
}

#[test]
fn native_survey_synthesizes_fit_multi_map_without_reduction() {
    verify(false, Some(SurveyFixture::DirectMultiSynthesis));
}

#[test]
fn sqlite_survey_reports_retryable_error_when_next_batch_probe_fails() {
    verify(true, Some(SurveyFixture::MapProbeFailure));
}

#[test]
fn native_survey_reports_retryable_error_when_next_batch_probe_fails() {
    verify(false, Some(SurveyFixture::MapProbeFailure));
}

#[test]
fn sqlite_survey_replays_the_durable_queued_batch_without_a_resident() {
    verify(true, Some(SurveyFixture::QueuedMapWithoutResident));
}

#[test]
fn native_survey_replays_the_durable_queued_batch_without_a_resident() {
    verify(false, Some(SurveyFixture::QueuedMapWithoutResident));
}

fn verify(sqlite: bool, survey: Option<SurveyFixture>) {
    let multi_synthesis = matches!(
        survey,
        Some(
            SurveyFixture::MultiSynthesis
                | SurveyFixture::MultiSynthesisMissingUsage
                | SurveyFixture::MultiSynthesisSettlementFault
                | SurveyFixture::DirectMultiSynthesis
        )
    );
    let reduce = survey.is_some_and(SurveyFixture::reduce);
    let remaining_reduce = survey.is_some_and(SurveyFixture::remaining_reduce);
    let second_map = survey.is_some_and(SurveyFixture::second_map);
    let seeds: Vec<String> = if reduce {
        (1..=151).map(|index| format!("2210.{index:05}")).collect()
    } else if second_map {
        (1..=26).map(|index| format!("2210.{index:05}")).collect()
    } else {
        SEEDS.into_iter().map(str::to_owned).collect()
    };
    let mock_seeds = seeds.clone();
    let root = scratch("research-public-birth");
    let sql = sqlite.then(|| manual_compaction_sql::Sidecar::start(&root));
    let native = (!sqlite).then(|| start_native_authority(&root, false));
    let connection = match &sql {
        Some(sql) => json!({"host":"127.0.0.1","port":sql.authority.port,"token":TOKEN,
            "backend":"sqlite","protocol":"storage.v1","ownerId":1}),
        None => json!({"host":"127.0.0.1","port":native.as_ref().unwrap().address.port(),
            "token":TOKEN,"tenantId":1,"ownerId":1}),
    };
    let config = root.join("resident-storage.json");
    std::fs::write(&config, connection.to_string()).unwrap();
    let store = StorageV2Client::new(read_connection_file(&config).unwrap()).unwrap();
    store.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
    let command = |operation: &str, payload: Value, id: &str| {
        store.command(operation, payload.as_object(), Some(id), None)
    };
    let query = |operation: &str, payload: Value| {
        store
            .query(operation, payload.as_object(), None, None)
            .unwrap()
    };
    let text = "Toy method, controlled comparison and measured outcome";
    let put_paper = |index: usize, text: &str, command_id: &str| {
        let id = format!("fixture-paper-{index}");
        let paper = json!({"id":id,"user_id":1,"arxiv_id":seeds[index],"title":id,
            "paper_hash":format!("{:x}", Sha256::digest(id.as_bytes())),
            "parsed_text":text,"parser_version":"fixture","page_count":1,"created_at":1,"updated_at":1});
        if let Some(sql) = &sql {
            sql.seed("paper.library.put", paper, command_id);
        } else {
            command("paper.library.put", paper, command_id).unwrap();
        }
    };
    for index in 0..seeds.len() {
        put_paper(index, text, &format!("seed-paper-{index}"));
    }
    let rejected = |digest: &str, seeds: Value, id: &str| {
        let task = format!("research-{digest}");
        let payload = json!({"namespace":"research.runs.v1","key":format!("1:{task}"),"user_id":1,
        "expected_version":"research-discovery-birth/v1","research_birth":{
          "direction":"Compare toy methods","lang":"en","n_ideas":6,"seed_arxiv_ids":seeds,
          "conversation_id":"research-conversation","source_tool":digest,"model":"fixture","primary_judges":2
        }});
        assert!(command("record.put", payload, id).is_err());
        for (namespace, key) in [
            ("research.runs.v1", format!("1:{task}")),
            (
                "research.model_budget_bindings.v1",
                format!("1:{:x}", Sha256::digest(task.as_bytes())),
            ),
        ] {
            assert!(query("record.get", json!({"namespace":namespace,"key":key})).is_null());
        }
    };
    rejected(
        &"a".repeat(64),
        json!(["2210.00001", "2210.00002", "2210.99999"]),
        "unowned-seed",
    );
    if let Some(sql) = &sql {
        sql.execute_fixture_sql("CREATE TRIGGER fail_research_enqueue BEFORE INSERT ON storage_worker_jobs
            WHEN NEW.task_kind='research-discovery-harvest' BEGIN SELECT RAISE(ABORT, 'forced Research enqueue failure'); END");
        rejected(&"b".repeat(64), json!(SEEDS), "failed-harvest-job");
        let index = query(
            "record.list",
            json!({"namespace":"research.run_index.v1","prefix":"1:","limit":10}),
        );
        assert_eq!(index, json!([]));
        sql.execute_fixture_sql("DROP TRIGGER fail_research_enqueue");
    }

    let changed_digest = "c".repeat(64);
    let changed_task = format!("research-{changed_digest}");
    let changed_key = format!("1:{changed_task}");
    let pending = json!({"namespace":"research.runs.v1","key":changed_key,"user_id":1,
    "expected_version":"research-discovery-birth/v1","research_birth":{
      "direction":"Compare pinned toy material","lang":"en","n_ideas":6,"seed_arxiv_ids":SEEDS,
      "conversation_id":"research-conversation","source_tool":changed_digest,"model":"fixture","primary_judges":2
    }});
    let accepted = command("record.put", pending.clone(), "pinned-research").unwrap();
    let dedup = command("record.put", pending, "pinned-research-retry").unwrap();
    assert_eq!(accepted["task_id"], changed_task);
    assert_eq!(dedup["job"]["taskId"], accepted["job"]["taskId"]);
    assert_eq!(dedup["deduped"], true);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let claim_job = |worker: &str| {
        let claim = command(
            "worker_job.claim_next",
            json!({"worker_id":worker,"task_kinds":["research-discovery-harvest"],"now_ms":now}),
            &format!("claim-research-harvest:{worker}"),
        )
        .unwrap();
        assert_eq!(claim["taskId"], accepted["job"]["taskId"]);
        claim["fencingToken"].as_u64().unwrap()
    };
    let defer_job = |worker: &str, fence: u64| {
        let deferred = command(
            "worker_job.defer",
            json!({"task_id":accepted["job"]["taskId"],"worker_id":worker,
                "fencing_token":fence,"now_ms":now,"available_at_ms":now,"replay_cursor":0,
                "observed_cancel_sequence":0}),
            &format!("defer-research-harvest:{worker}"),
        )
        .unwrap();
        assert_eq!(deferred["ok"], true);
    };
    let old_worker = "first-harvest-worker";
    let old_fence = claim_job(old_worker);
    defer_job(old_worker, old_fence);
    let new_worker = "replacement-harvest-worker";
    let new_fence = claim_job(new_worker);
    assert!(new_fence > old_fence);
    let mut harvest = json!({"namespace":"research.runs.v1","key":changed_key,"user_id":1,
        "expected_version":"research-discovery-harvest/v1"});
    assert!(command("record.put", harvest.clone(), "missing-harvest-fence").is_err());
    harvest["worker_claim"] = json!({"worker_id":old_worker,"fencing_token":old_fence});
    assert!(command("record.put", harvest, "stale-harvest-fence").is_err());
    assert_eq!(
        query(
            "record.get",
            json!({"namespace":"research.runs.v1","key":changed_key})
        )["version"],
        1
    );
    defer_job(new_worker, new_fence);
    let changed = text.replacen("Toy", "Two", 1);
    assert_eq!(changed.len(), text.len());
    put_paper(0, &changed, "change-only-parsed-bytes");

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = listener.local_addr().unwrap();
    let (seen, captured) = mpsc::channel();
    let (release_map, wait_for_intent) = mpsc::channel();
    let (release_followup, wait_for_followup_intent) = mpsc::channel();
    let synthesize = survey.is_some_and(SurveyFixture::synthesis);
    let queued_without_resident = matches!(survey, Some(SurveyFixture::QueuedMapWithoutResident));
    let map_calls = if reduce {
        7
    } else if second_map && !queued_without_resident {
        2
    } else {
        usize::from(survey.is_some())
    };
    let mock = thread::spawn(move || {
        let calls = 2
            + map_calls
            + usize::from(synthesize || reduce)
            + usize::from(remaining_reduce)
            + usize::from(multi_synthesis);
        for call_index in 0..calls {
            let (mut reader, mut body) = {
                let (socket, _) = listener.accept().unwrap();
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
                    if let Some(length) = line.to_ascii_lowercase().strip_prefix("content-length:")
                    {
                        size = length.trim().parse::<usize>().unwrap();
                    }
                }
                let mut bytes = vec![0; size];
                reader.read_exact(&mut bytes).unwrap();
                let body: Value = serde_json::from_slice(&bytes).unwrap();
                (reader, body)
            };
            if call_index == 0 {
                let eager = body["tools"].as_array().is_some_and(|tools| {
                    tools
                        .iter()
                        .any(|tool| tool["function"]["name"] == "produce_research")
                });
                if !eager {
                    assert!(
                        body["tools"].as_array().is_some_and(|tools| {
                            tools
                                .iter()
                                .any(|t| t["function"]["name"] == "search_tools")
                                && tools.iter().any(|t| t["function"]["name"] == "execute")
                        }),
                        "missing search_tools/execute gateway on Round-0 wire: {body}"
                    );
                    let search_data = json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"search-produce-research",
                        "type":"function","function":{"name":"search_tools","arguments":"{\"query\":\"produce_research\"}"}}]},
                        "finish_reason":"tool_calls"}],"usage":{"prompt_tokens":5,"completion_tokens":4,"total_tokens":9}});
                    let search_stream = format!("data: {search_data}\n\ndata: [DONE]\n\n");
                    let search_response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{search_stream}",
                        search_stream.len()
                    );
                    reader
                        .get_mut()
                        .write_all(search_response.as_bytes())
                        .unwrap();
                    let (socket, _) = listener.accept().unwrap();
                    socket
                        .set_read_timeout(Some(Duration::from_secs(10)))
                        .unwrap();
                    let mut next_reader = BufReader::new(socket);
                    let mut size = 0;
                    for line in next_reader.by_ref().lines() {
                        let line = line.unwrap();
                        if line.is_empty() {
                            break;
                        }
                        if let Some(length) =
                            line.to_ascii_lowercase().strip_prefix("content-length:")
                        {
                            size = length.trim().parse::<usize>().unwrap();
                        }
                    }
                    let mut bytes = vec![0; size];
                    next_reader.read_exact(&mut bytes).unwrap();
                    body = serde_json::from_slice(&bytes).unwrap();
                    reader = next_reader;
                }
            }
            seen.send(body.clone()).unwrap();
            let data = if call_index == 0 {
                let args = json!({"direction":"Compare toy methods","seed_arxiv_ids":mock_seeds});
                json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"research-tool",
                    "type":"function","function":{"name":"produce_research","arguments":args.to_string()}}]},
                    "finish_reason":"tool_calls"}],"usage":{"prompt_tokens":5,"completion_tokens":4,"total_tokens":9}})
            } else if call_index == 1 {
                json!({"choices":[{"index":0,"delta":{"content":"Research accepted."},"finish_reason":"stop"}],
                    "usage":{"prompt_tokens":8,"completion_tokens":2,"total_tokens":10}})
            } else if call_index < 2 + map_calls && (call_index == 2 || reduce) {
                if call_index == 2 {
                    wait_for_intent
                        .recv_timeout(Duration::from_secs(20))
                        .unwrap();
                } else {
                    wait_for_followup_intent
                        .recv_timeout(Duration::from_secs(20))
                        .unwrap();
                }
                let map = if reduce {
                    json!({"summary":"s".repeat(1600),"support":"p".repeat(1600),"counterevidence":"c".repeat(1600),"method_matrix":[{"paper":mock_seeds[(call_index - 2)*MAP_BATCH_MAX_ITEMS],"method":"toy"}]})
                } else {
                    json!({"summary":"Compared saved methods","support":"Three sources",
                        "counterevidence":"Limited coverage","method_matrix":[{"paper":SEEDS[0],"method":"toy"}]})
                };
                let mut data = json!({"choices":[{"index":0,"delta":{"content":map.to_string()},
                    "finish_reason":"stop"}]});
                if !matches!(survey, Some(SurveyFixture::MissingUsage)) {
                    data["usage"] =
                        json!({"prompt_tokens":137,"completion_tokens":41,"total_tokens":178});
                }
                data
            } else {
                wait_for_followup_intent
                    .recv_timeout(Duration::from_secs(20))
                    .unwrap();
                let final_synthesis = multi_synthesis && call_index + 1 == calls;
                let mut result = if final_synthesis {
                    json!({"survey_md":"The complete frozen corpus was surveyed.",
                        "gap_map":{"open_gaps":[{"gap":"Fixture gap awaits independent evidence."}]}})
                } else if reduce {
                    json!({"summary":"Combined methods","support":"Grouped support","counterevidence":"Grouped contrary evidence"})
                } else if second_map {
                    json!({"summary":"Compared the final saved method","support":"Last source",
                        "counterevidence":"Single-source batch","method_matrix":[{"paper":mock_seeds[MAP_BATCH_MAX_ITEMS],"method":"toy"}]})
                } else {
                    json!({"survey_md":"The reviewed snapshots compared toy methods.",
                        "gap_map":{"open_gaps":[{"gap":"Unmeasured synthetic fixture result"}]}})
                };
                if result.get("survey_md").is_some() {
                    let prompt: Value =
                        serde_json::from_str(body["messages"][1]["content"].as_str().unwrap())
                            .unwrap();
                    let card = &prompt["evidence_cards"][0]["card_id"];
                    assert!(
                        card.is_string(),
                        "missing the first map's card in synthesis: {prompt}"
                    );
                    result["evidence_refs"] = json!([
                        {"gap_index":0,"card_id":card},
                        {"gap_index":0,"card_id":card},
                        {"gap_index":0,"card_id":"000000000000000000000000"},
                        {"gap_index":1,"card_id":card},
                        {"gap_index":0,"card_id":card,"quote":"fabricated excerpt"}
                    ]);
                    result["bound_evidence_refs"] =
                        json!([{"source_span":{"quote":"fabricated proof"}}]);
                }
                let mut data = json!({"choices":[{"index":0,"delta":{"content":result.to_string()},
                    "finish_reason":"stop"}]});
                let missing_final_group = call_index == 3 + map_calls
                    && matches!(survey, Some(SurveyFixture::RemainingReduceMissingUsage));
                let missing_synthesis = final_synthesis
                    && matches!(survey, Some(SurveyFixture::MultiSynthesisMissingUsage));
                if !missing_final_group
                    && !missing_synthesis
                    && !matches!(
                        survey,
                        Some(
                            SurveyFixture::SynthesisMissingUsage
                                | SurveyFixture::SecondMapMissingUsage
                                | SurveyFixture::ReduceMissingUsage
                        )
                    )
                {
                    data["usage"] =
                        json!({"prompt_tokens":70,"completion_tokens":24,"total_tokens":94});
                }
                data
            };
            let stream = format!("data: {data}\n\ndata: [DONE]\n\n");
            write!(reader.get_mut(), "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{stream}", stream.len()).unwrap();
        }
        listener.set_nonblocking(true).unwrap();
        listener
    });
    let server = start_server_at_connection(root.clone(), connection, |_, command| {
        command
            .env("TOFU_PROCESS_ROLE", "api")
            .env_remove("TOFU_PROJECT_PATH");
    });
    let state = root.join("data/execution-service.json");
    let log = root.join("research-birth-resident.stderr");
    let mut resident = RunningServer {
        child: Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "checkpoint_continue::resident_child",
                "--nocapture",
            ])
            .env("TOFU_CHECKPOINT_FIXTURE", &root)
            .env("TOFU_CHECKPOINT_MOCK", format!("http://{endpoint}"))
            .env("TOFU_TEST_GUIDANCE_STATE", &state)
            .stdout(Stdio::piped())
            .stderr(std::fs::File::create(&log).unwrap())
            .spawn()
            .unwrap(),
        address: endpoint,
        data_dir: root.clone(),
        stderr: Arc::new(Mutex::new(String::new())),
    };
    checkpoint_continue::wait_for_resident_ready(&mut resident, &state, &log);
    let response = request_with_body(server.address, "POST", "/api/v4/conversations/research-conversation/turns", None,
        &json!({"commandId":"start-native-research","message":"Start research on the three saved papers",
            "conversation":{"allowCreate":true},"config":{"model":"fixture"}}).to_string());
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    let first = captured
        .recv_timeout(Duration::from_secs(20))
        .unwrap_or_else(|error| panic!("{error}: {}", std::fs::read_to_string(&log).unwrap()));
    let eager_research = first["tools"]
        .as_array()
        .unwrap()
        .iter()
        .any(|tool| tool["function"]["name"] == "produce_research");
    let searched_research = first["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "tool" && m["tool_call_id"] == "search-produce-research")
        .and_then(|m| m["content"].as_str())
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .and_then(|doc| doc["items"].as_array().cloned())
        .is_some_and(|items| items.iter().any(|item| item["name"] == "produce_research"));
    assert!(
        eager_research || searched_research,
        "produce_research must be advertised eagerly or discoverable via search_tools: {first}"
    );
    let second = captured
        .recv_timeout(Duration::from_secs(20))
        .unwrap_or_else(|error| panic!("{error}: {}", std::fs::read_to_string(&log).unwrap()));
    let tool_result = second["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "tool" && message["tool_call_id"] == "research-tool")
        .unwrap();
    let tool_result: Value =
        serde_json::from_str(tool_result["content"].as_str().unwrap()).unwrap();
    assert_eq!(tool_result["ok"], true, "{tool_result}");
    let task = tool_result["task_id"].as_str().unwrap();
    let key = format!("1:{task}");
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let job = query(
            "worker_job.get",
            json!({"task_id":format!("research-harvest:1:{task}"),"user_id":1}),
        );
        if job["status"] == "succeeded" {
            break;
        }
        assert!(
            job["status"] != "failed" && Instant::now() < deadline,
            "{job}: {}",
            std::fs::read_to_string(&log).unwrap()
        );
        thread::sleep(Duration::from_millis(20));
    }
    let changed = query(
        "record.get",
        json!({"namespace":"research.runs.v1","key":changed_key}),
    );
    assert_eq!(changed["value"]["status"], "error", "{changed}");
    assert!(changed["value"]["checkpoint"]["stages"]["harvest"].is_null());
    let run = query(
        "record.get",
        json!({"namespace":"research.runs.v1","key":key}),
    );
    assert_eq!(run["version"], 2);
    assert_eq!(run["value"]["status"], "interrupted");
    assert_eq!(
        run["value"]["checkpoint"]["native_discovery_plan_v1"]["admission"]["model"],
        "fixture"
    );
    assert_eq!(
        run["value"]["checkpoint"]["native_discovery_plan_v1"]["admission"]["primary_judges"],
        2
    );
    let harvest = &run["value"]["checkpoint"]["stages"]["harvest"]["artifact"];
    assert_eq!(harvest["arxiv_ids"], json!(seeds));
    assert_eq!(harvest["cache_hits"], seeds.len());
    let inputs = &run["value"]["checkpoint"]["native_discovery_plan_v1"]["inputs"];
    assert_eq!(
        inputs[0]["parsedTextSha256"],
        format!(
            "{:x}",
            Sha256::digest(text.replacen("Toy", "Two", 1).as_bytes())
        )
    );
    let mut canonical_inputs = inputs.clone();
    canonical_inputs.sort_all_objects();
    assert_eq!(
        harvest["inputs_sha256"],
        format!(
            "{:x}",
            Sha256::digest(canonical_inputs.to_string().as_bytes())
        )
    );
    assert_eq!(harvest["usage"]["total_tokens"], 0);
    assert!(run["value"]["checkpoint"]["stages"]["survey"].is_null());
    assert!(run["value"]["checkpoint"]["evaluation_plan_v1"].is_null());
    let budget_key = format!("1:{:x}", Sha256::digest(task.as_bytes()));
    let budget = query(
        "record.get",
        json!({"namespace":"research.model_budget_bindings.v1","key":budget_key}),
    );
    assert_eq!(budget["version"], 1);
    assert_eq!(
        budget["value"]["execution_limits"]["max_tokens"],
        Value::Null
    );
    let detail = get(server.address, &format!("/api/v4/research/records/{task}"));
    assert!(
        detail.starts_with("HTTP/1.1 200 ")
            && detail.contains("stage_done")
            && !detail.contains("native_discovery_plan_v1"),
        "{detail}"
    );
    wait_for_survey_resume_ready(server.address, task);
    assert!(query(
        "worker_job.get",
        json!({"task_id":format!("research-survey-map:1:{task}"),"user_id":1})
    )
    .is_null());
    let index = get(server.address, "/api/v4/research/records");
    assert!(
        index.starts_with("HTTP/1.1 200 ") && index.contains(task),
        "{index}"
    );
    if let Some(survey) = survey {
        let route = format!("/api/v4/research/records/{task}/resume");
        let response = request_survey_dispatch(server.address, &route);
        assert!(response.starts_with("HTTP/1.1 202 "), "{response}");
        let request = captured
            .recv_timeout(Duration::from_secs(20))
            .unwrap_or_else(|error| panic!("{error}: {}", std::fs::read_to_string(&log).unwrap()));
        assert_eq!(request["model"], "fixture");
        assert_eq!(request["stream_options"]["include_usage"], true);
        let sent = request["messages"][1]["content"].as_str().unwrap();
        let prompt: Value = serde_json::from_str(sent).unwrap();
        let first_batch = seeds.len().min(MAP_BATCH_MAX_ITEMS);
        assert_eq!(prompt["cards"].as_array().unwrap().len(), first_batch);
        assert_eq!(prompt["cards"][0]["quote"], text.replacen("Toy", "Two", 1));
        assert_eq!(prompt["cards"][0]["entailment"], "unverified");

        let journal_rows = || {
            let payload = json!({"namespace":"research.physical_model_attempts.v1",
                "prefix":format!("{budget_key}-"),"limit":32,"user_id":1});
            match &sql {
                Some(sidecar) => sidecar.query_fixture("record.list", payload),
                None => query("record.list", payload),
            }
        };
        let intent = journal_rows();
        assert_eq!(intent.as_array().unwrap().len(), 1, "{intent}");
        assert_eq!(intent[0]["value"]["phase"], "dispatch_intent");
        assert_eq!(intent[0]["value"]["usage_complete"], false);
        assert!(!survey_resume_hint(server.address, task));
        assert!(intent[0]["value"]["reserved_tokens"].as_u64().unwrap() >= 4_000);
        let dup = request_with_body(server.address, "POST", &route, None, "{}");
        assert!(
            dup.starts_with("HTTP/1.1 202 ") && dup.contains("\"deduped\":true"),
            "{dup}"
        );
        if matches!(survey, SurveyFixture::SettlementFault) {
            sql.as_ref().unwrap().execute_fixture_sql(
                "CREATE TRIGGER fail_survey_settlement BEFORE UPDATE ON storage_records
                 WHEN NEW.namespace='research.runs.v1'
                 BEGIN SELECT RAISE(ABORT, 'forced Survey settlement failure'); END",
            );
        }
        release_map.send(()).unwrap();

        let completed =
            matches!(survey, SurveyFixture::Complete) || synthesize || second_map || reduce;
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let job = query(
                "worker_job.get",
                json!({
                    "task_id":format!("research-survey-map:1:{task}"),"user_id":1
                }),
            );
            if matches!(job["status"].as_str(), Some("succeeded" | "failed")) {
                assert_eq!(
                    job["status"],
                    if completed { "succeeded" } else { "failed" },
                    "{job}"
                );
                break;
            }
            assert!(
                Instant::now() < deadline,
                "{job}: {}",
                std::fs::read_to_string(&log).unwrap()
            );
            thread::sleep(Duration::from_millis(20));
        }
        let run = query(
            "record.get",
            json!({"namespace":"research.runs.v1","key":key}),
        );
        let checkpoint = &run["value"]["checkpoint"];
        assert_eq!(run["version"], if completed { 4 } else { 3 });
        assert!(checkpoint["stages"]["survey"].is_null());
        assert!(checkpoint["stages"]["ideate"].is_null());
        let evidence = &checkpoint["survey_map_v1"];
        assert_eq!(evidence["intent"]["paper_ids"], json!(seeds[..first_batch]));
        let rows = journal_rows();
        assert_eq!(
            rows.as_array().unwrap().len(),
            if completed { 2 } else { 1 }
        );
        if completed {
            assert_eq!(rows[1]["value"]["reported_tokens"], 178);
            assert_eq!(rows[1]["value"]["account_observed_tokens"], 178);
            assert_eq!(
                evidence["settlement"]["response"]["map_summary"]["summary"]["paper_ids"],
                json!(seeds[..first_batch])
            );
        } else {
            assert!(evidence["settlement"].is_null());
        }
        if reduce || synthesize || second_map {
            wait_for_survey_resume_ready(server.address, task);
        }
        if queued_without_resident {
            use tofu_contracts::research_survey_map::Phase;

            resident.child.kill().unwrap();
            resident.child.wait().unwrap();
            let phase = Phase::MapBatch(2);
            let job_id = phase.job_id(1, task);
            let queued_at = std::time::UNIX_EPOCH.elapsed().unwrap().as_millis() as u64;
            let admission = json!({
                "task_id":job_id,"user_id":1,"task_kind":phase.kind(),
                "idempotency_key":job_id,"now_ms":queued_at,
                "payload":{"researchTaskId":task,"surveyBatchOrdinal":2},
            });
            let receipt = command("worker_job.enqueue", admission, "queued-survey-batch").unwrap();
            assert_eq!(receipt["created"], true, "{receipt}");
            let job = json!({"task_id":job_id,"user_id":1});
            assert_eq!(query("worker_job.get", job.clone())["status"], "queued");
            assert!(!survey_resume_hint(server.address, task));
            let replay = request_with_body(server.address, "POST", &route, None, "{}");
            let replay = knowledge_batch_upload::json_response(&replay, 202);
            assert_eq!(
                replay["data"],
                json!({
                    "task_id":task,"stage":"survey","survey_map":"queued","queued":true,"deduped":true,
                })
            );
            assert_eq!(query("worker_job.get", job), receipt["job"]);
            assert_eq!(
                query(
                    "record.get",
                    json!({"namespace":"research.runs.v1","key":key})
                ),
                run
            );
            assert_eq!(journal_rows(), rows);
            assert_eq!(
                mock.join().unwrap().accept().unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock
            );
            return;
        }
        if matches!(survey, SurveyFixture::MapProbeFailure) {
            let connector = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = connector.local_addr().unwrap().port();
            let original = std::fs::read(&state).unwrap();
            let mut unavailable: Value = serde_json::from_slice(&original).unwrap();
            unavailable["commandControl"]["port"] = json!(port);
            std::fs::write(&state, unavailable.to_string()).unwrap();
            let refused = thread::spawn(move || {
                connector.set_nonblocking(true).unwrap();
                let deadline = Instant::now() + Duration::from_secs(20);
                let mut stream = loop {
                    match connector.accept() {
                        Ok((stream, _)) => break stream,
                        Err(error)
                            if error.kind() == std::io::ErrorKind::WouldBlock
                                && Instant::now() < deadline =>
                        {
                            thread::sleep(Duration::from_millis(20));
                        }
                        Err(error) => panic!("expected resident health probe: {error}"),
                    }
                };
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                stream.read_exact(&mut [0]).unwrap();
            });
            let response = request_with_body(server.address, "POST", &route, None, "{}");
            std::fs::write(&state, original).unwrap();
            refused.join().unwrap();
            assert!(
                response.starts_with("HTTP/1.1 503 ")
                    && response.contains("research_survey_runtime_unavailable"),
                "{response}"
            );
            assert!(query(
                "worker_job.get",
                json!({
                    "task_id":format!("research-survey-map-batch:1:{task}:2"),"user_id":1
                })
            )
            .is_null());
            assert_eq!(
                query(
                    "record.get",
                    json!({"namespace":"research.runs.v1","key":key})
                ),
                run,
                "an unavailable execution owner must not advance the saved Survey run"
            );
            assert_eq!(journal_rows(), rows);
        }
        let (settled, retained_rows) = if reduce {
            for ordinal in 2..=map_calls {
                let response = request_survey_dispatch(server.address, &route);
                assert!(response.starts_with("HTTP/1.1 202 "), "{response}");
                let call = captured.recv_timeout(Duration::from_secs(20)).unwrap();
                assert!(call["messages"][0]["content"]
                    .as_str()
                    .unwrap()
                    .contains("Phase: map"));
                let payload: Value =
                    serde_json::from_str(call["messages"][1]["content"].as_str().unwrap()).unwrap();
                let ids = payload["cards"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|card| card["arxiv_id"].as_str().unwrap())
                    .collect::<Vec<_>>();
                assert_eq!(
                    ids,
                    seeds[(ordinal - 1) * MAP_BATCH_MAX_ITEMS
                        ..(ordinal * MAP_BATCH_MAX_ITEMS).min(seeds.len())]
                );
                release_followup.send(()).unwrap();
                wait_survey_fixture_job(
                    &query,
                    &format!("research-survey-map-batch:1:{task}:{ordinal}"),
                    "succeeded",
                    &log,
                );
            }
            let maps = journal_rows();
            assert_eq!(maps.as_array().unwrap().len(), 14);
            assert_eq!(maps[13]["value"]["account_observed_tokens"], 1_246);
            let resumed = request_survey_dispatch(server.address, &route);
            assert!(
                resumed.starts_with("HTTP/1.1 202 ") && resumed.contains("survey_reduce"),
                "{resumed}"
            );
            let call = captured.recv_timeout(Duration::from_secs(20)).unwrap();
            assert_eq!(call["model"], "fixture");
            assert_eq!(call["stream_options"]["include_usage"], true);
            assert!(call["messages"][0]["content"]
                .as_str()
                .unwrap()
                .contains("Phase: reduce"));
            let payload: Value =
                serde_json::from_str(call["messages"][1]["content"].as_str().unwrap()).unwrap();
            let summaries = payload["summaries"].as_array().unwrap();
            assert_eq!(summaries.len(), 4);
            let ids = summaries
                .iter()
                .flat_map(|summary| summary["paper_ids"].as_array().unwrap())
                .map(|id| id.as_str().unwrap())
                .collect::<Vec<_>>();
            assert_eq!(ids, seeds[..100]);
            let reserved = journal_rows();
            let entries = reserved.as_array().unwrap();
            assert_eq!(entries.len(), 15);
            assert_eq!(&entries[..14], maps.as_array().unwrap());
            assert_eq!(reserved[14]["value"]["attempt_ordinal"], 8);
            assert_eq!(reserved[14]["value"]["phase"], "dispatch_intent");
            assert_eq!(
                reserved[14]["value"]["producer_id"],
                maps[0]["value"]["producer_id"]
            );
            assert_eq!(reserved[14]["value"]["account_observed_tokens"], 1_246);
            let duplicate = request_with_body(server.address, "POST", &route, None, "{}");
            assert!(
                duplicate.starts_with("HTTP/1.1 202 ") && duplicate.contains("\"deduped\":true"),
                "{duplicate}"
            );
            if matches!(survey, SurveyFixture::ReduceSettlementFault) {
                sql.as_ref().unwrap().execute_fixture_sql(
                    "CREATE TRIGGER fail_survey_reduce_settlement BEFORE UPDATE ON storage_records
                    WHEN NEW.namespace='research.runs.v1'
                    BEGIN SELECT RAISE(ABORT, 'forced reduce settlement failure'); END",
                );
            }
            release_followup.send(()).unwrap();
            let settled = matches!(survey, SurveyFixture::Reduce) || remaining_reduce;
            wait_survey_fixture_job(
                &query,
                &format!("research-survey-reduce:1:{task}"),
                if settled { "succeeded" } else { "failed" },
                &log,
            );
            let current = query(
                "record.get",
                json!({"namespace":"research.runs.v1","key":key}),
            );
            assert_eq!(current["version"], if settled { 18 } else { 17 });
            let checkpoint = &current["value"]["checkpoint"];
            assert!(checkpoint["stages"]["survey"].is_null());
            assert!(checkpoint["survey_synthesis_v1"].is_null());
            let reduction = &checkpoint["survey_reduce_v1"];
            assert_eq!(reduction["intent"]["paper_ids"], json!(seeds[..100]));
            let actual = journal_rows();
            if settled {
                let reduced = &reduction["settlement"]["response"]["reduce_summary"];
                assert_eq!(reduced["paper_ids"], json!(seeds[..100]));
                assert_eq!(reduced["summary"], "Combined methods");
                assert_eq!(reduced["counterevidence"], "Grouped contrary evidence");
                let result = actual.as_array().unwrap();
                assert_eq!(result.len(), 16);
                assert_eq!(&result[..15], entries);
                assert_eq!(actual[15]["value"]["reported_tokens"], 94);
                assert_eq!(actual[15]["value"]["account_observed_tokens"], 1_340);
            } else {
                assert!(reduction["settlement"].is_null());
                assert_eq!(actual, reserved);
            }
            (settled, actual)
        } else if synthesize || second_map {
            let resumed = request_survey_dispatch(server.address, &route);
            let phase = if second_map {
                "survey_map"
            } else {
                "survey_synthesis"
            };
            assert!(
                resumed.starts_with("HTTP/1.1 202 ") && resumed.contains(phase),
                "{resumed}"
            );
            let request = captured.recv_timeout(Duration::from_secs(20)).unwrap();
            assert_eq!(request["model"], "fixture");
            assert_eq!(request["stream_options"]["include_usage"], true);
            let expected_phase = if second_map { "map" } else { "synthesis" };
            assert!(request["messages"][0]["content"]
                .as_str()
                .unwrap()
                .contains(&format!("Phase: {expected_phase}")));
            let sent = request["messages"][1]["content"].as_str().unwrap();
            let prompt: Value = serde_json::from_str(sent).unwrap();
            if second_map {
                let cards = prompt["cards"].as_array().unwrap();
                assert_eq!(cards.len(), 1);
                assert_eq!(cards[0]["arxiv_id"], seeds[MAP_BATCH_MAX_ITEMS]);
                assert_eq!(cards[0]["entailment"], "unverified");
            } else {
                assert_eq!(prompt["summaries"][0]["paper_ids"], json!(SEEDS));
                assert_eq!(
                    prompt["evidence_cards"][0]["arxiv_id"], SEEDS[0],
                    "missing frozen synthesis evidence: {prompt}"
                );
                assert_eq!(prompt["summaries"][0]["support"], "Three sources");
                assert_eq!(
                    prompt["summaries"][0]["counterevidence"],
                    "Limited coverage"
                );
                assert_eq!(prompt["method_matrix"][0]["paper"], SEEDS[0]);
            }
            let reserved = journal_rows();
            let reserved_rows = reserved.as_array().unwrap();
            assert_eq!(reserved_rows.len(), 3);
            assert_eq!(&reserved_rows[..2], rows.as_array().unwrap());
            assert_eq!(reserved[2]["value"]["attempt_ordinal"], 2);
            assert_eq!(reserved[2]["value"]["phase"], "dispatch_intent");
            assert_eq!(reserved[2]["value"]["account_observed_tokens"], 178);
            assert_eq!(
                reserved[2]["value"]["producer_id"],
                reserved[0]["value"]["producer_id"]
            );
            let duplicate = request_with_body(server.address, "POST", &route, None, "{}");
            assert!(
                duplicate.starts_with("HTTP/1.1 202 ") && duplicate.contains("\"deduped\":true"),
                "{duplicate}"
            );
            if matches!(
                survey,
                SurveyFixture::SynthesisSettlementFault | SurveyFixture::SecondMapSettlementFault
            ) {
                sql.as_ref().unwrap().execute_fixture_sql(
                    "CREATE TRIGGER fail_survey_synthesis_settlement BEFORE UPDATE ON storage_records
                     WHEN NEW.namespace='research.runs.v1'
                     BEGIN SELECT RAISE(ABORT, 'forced synthesis settlement failure'); END",
                );
            }
            release_followup.send(()).unwrap();

            let settled = matches!(
                survey,
                SurveyFixture::Synthesis
                    | SurveyFixture::SecondMap
                    | SurveyFixture::DirectMultiSynthesis
                    | SurveyFixture::MapProbeFailure
            );
            let job_id = if second_map {
                format!("research-survey-map-batch:1:{task}:2")
            } else {
                format!("research-survey-synthesis:1:{task}")
            };
            let deadline = Instant::now() + Duration::from_secs(20);
            loop {
                let job = query(
                    "worker_job.get",
                    json!({
                        "task_id":job_id,"user_id":1
                    }),
                );
                if matches!(job["status"].as_str(), Some("succeeded" | "failed")) {
                    assert_eq!(
                        job["status"],
                        if settled { "succeeded" } else { "failed" },
                        "{job}"
                    );
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "{job}: {}",
                    std::fs::read_to_string(&log).unwrap()
                );
                thread::sleep(Duration::from_millis(20));
            }
            let current = query(
                "record.get",
                json!({"namespace":"research.runs.v1","key":key}),
            );
            assert_eq!(current["version"], if settled { 6 } else { 5 });
            let current_checkpoint = &current["value"]["checkpoint"];
            assert!(current_checkpoint["stages"]["survey"].is_null());
            assert_eq!(
                current_checkpoint["survey_map_v1"],
                checkpoint["survey_map_v1"]
            );
            let followup = if second_map {
                &current_checkpoint["survey_map_batches_v1"][0]
            } else {
                &current_checkpoint["survey_synthesis_v1"]
            };
            let actual = journal_rows();
            if settled {
                if second_map {
                    assert_eq!(
                        followup["intent"]["paper_ids"],
                        json!([seeds[MAP_BATCH_MAX_ITEMS]])
                    );
                    assert_eq!(
                        followup["settlement"]["response"]["map_summary"]["summary"]["paper_ids"],
                        json!([seeds[MAP_BATCH_MAX_ITEMS]])
                    );
                    assert!(current_checkpoint["survey_synthesis_v1"].is_null());
                } else {
                    let result = &followup["settlement"]["response"]["synthesis"];
                    assert_survey_markdown(
                        result,
                        "The reviewed snapshots compared toy methods.",
                        &seeds,
                    );
                    assert_eq!(result["gap_evidence_verified"], false);
                    assert_bound_evidence(result, &text.replacen("Toy", "Two", 1));

                    assert_public_survey_evidence(&server, task, result);
                    if matches!(survey, SurveyFixture::Synthesis) {
                        if let Some(sql) = &sql {
                            assert_other_owner_cannot_read_survey_evidence(sql, task);
                        }
                    }
                    assert_eq!(
                        result["gap_map"]["hierarchy_summaries"][0]["paper_ids"],
                        json!(SEEDS)
                    );
                    assert_eq!(result["gap_map"]["method_matrix"][0]["paper"], SEEDS[0]);
                }
                let entries = actual.as_array().unwrap();
                assert_eq!(entries.len(), 4);
                assert_eq!(&entries[..3], reserved_rows);
                assert_eq!(actual[3]["value"]["attempt_ordinal"], 2);
                assert_eq!(actual[3]["value"]["reported_tokens"], 94);
                assert_eq!(actual[3]["value"]["account_observed_tokens"], 272);
                assert_eq!(
                    actual[3]["value"]["producer_id"],
                    actual[0]["value"]["producer_id"]
                );
            } else {
                assert!(followup["settlement"].is_null());
                assert_eq!(actual, reserved);
            }
            (settled, actual)
        } else {
            (completed, rows)
        };
        let (settled, retained_rows) = if remaining_reduce {
            assert!(settled);
            let first_group = retained_rows;
            let first_rows = first_group.as_array().unwrap();
            assert_eq!(first_rows.len(), 16);
            let resumed = request_survey_dispatch(server.address, &route);
            assert!(
                resumed.starts_with("HTTP/1.1 202 ") && resumed.contains("survey_reduce"),
                "{resumed}"
            );
            let call = captured.recv_timeout(Duration::from_secs(20)).unwrap();
            assert_eq!(call["model"], "fixture");
            assert_eq!(call["stream_options"]["include_usage"], true);
            assert!(call["messages"][0]["content"]
                .as_str()
                .unwrap()
                .contains("Phase: reduce"));
            let payload: Value =
                serde_json::from_str(call["messages"][1]["content"].as_str().unwrap()).unwrap();
            let summaries = payload["summaries"].as_array().unwrap();
            assert_eq!(summaries.len(), 3);
            let ids = summaries
                .iter()
                .flat_map(|summary| summary["paper_ids"].as_array().unwrap())
                .map(|id| id.as_str().unwrap())
                .collect::<Vec<_>>();
            assert_eq!(ids, seeds[100..]);
            let reserved = journal_rows();
            let entries = reserved.as_array().unwrap();
            assert_eq!(entries.len(), 17);
            assert_eq!(&entries[..16], first_rows);
            assert_eq!(reserved[16]["value"]["attempt_ordinal"], 9);
            assert_eq!(reserved[16]["value"]["phase"], "dispatch_intent");
            assert_eq!(
                reserved[16]["value"]["producer_id"],
                first_group[0]["value"]["producer_id"]
            );
            assert_eq!(reserved[16]["value"]["account_observed_tokens"], 1_340);
            let duplicate = request_with_body(server.address, "POST", &route, None, "{}");
            assert!(
                duplicate.starts_with("HTTP/1.1 202 ") && duplicate.contains("\"deduped\":true"),
                "{duplicate}"
            );
            if matches!(survey, SurveyFixture::RemainingReduceSettlementFault) {
                sql.as_ref().unwrap().execute_fixture_sql(
                    "CREATE TRIGGER fail_remaining_survey_reduce_settlement BEFORE UPDATE ON storage_records
                    WHEN NEW.namespace='research.runs.v1'
                    BEGIN SELECT RAISE(ABORT, 'forced remaining reduce settlement failure'); END",
                );
            }
            release_followup.send(()).unwrap();
            let settled = matches!(
                survey,
                SurveyFixture::RemainingReduce
                    | SurveyFixture::MultiSynthesis
                    | SurveyFixture::MultiSynthesisMissingUsage
                    | SurveyFixture::MultiSynthesisSettlementFault
            );
            wait_survey_fixture_job(
                &query,
                &format!("research-survey-reduce-group:1:{task}:2"),
                if settled { "succeeded" } else { "failed" },
                &log,
            );
            let current = query(
                "record.get",
                json!({"namespace":"research.runs.v1","key":key}),
            );
            assert_eq!(current["version"], if settled { 20 } else { 19 });
            let checkpoint = &current["value"]["checkpoint"];
            assert!(checkpoint["stages"]["survey"].is_null());
            assert!(checkpoint["survey_synthesis_v1"].is_null());
            assert_eq!(
                checkpoint["survey_reduce_v1"]["settlement"]["response"]["reduce_summary"]
                    ["paper_ids"],
                json!(seeds[..100])
            );
            let reduction = &checkpoint["survey_reduce_groups_v1"][0];
            assert_eq!(reduction["intent"]["paper_ids"], json!(seeds[100..]));
            let actual = journal_rows();
            if settled {
                let reduced = &reduction["settlement"]["response"]["reduce_summary"];
                assert_eq!(reduced["paper_ids"], json!(seeds[100..]));
                assert_eq!(reduced["counterevidence"], "Grouped contrary evidence");
                let result = actual.as_array().unwrap();
                assert_eq!(result.len(), 18);
                assert_eq!(&result[..17], entries);
                assert_eq!(actual[17]["value"]["reported_tokens"], 94);
                assert_eq!(actual[17]["value"]["account_observed_tokens"], 1_434);
            } else {
                assert!(reduction["settlement"].is_null());
                assert_eq!(actual, reserved);
            }
            (settled, actual)
        } else {
            (settled, retained_rows)
        };
        let (settled, retained_rows) = if multi_synthesis {
            assert!(settled);
            let prefix = retained_rows;
            let expected_count = if reduce { 18 } else { 4 };
            let previous_tokens = if reduce { 1_434 } else { 272 };
            let published_ordinal = expected_count / 2 + 1;
            let original_rows = prefix.as_array().unwrap();
            assert_eq!(original_rows.len(), expected_count);
            let resumed = request_survey_dispatch(server.address, &route);
            assert!(
                resumed.starts_with("HTTP/1.1 202 ") && resumed.contains("survey_synthesis"),
                "{resumed}"
            );
            let call = captured.recv_timeout(Duration::from_secs(20)).unwrap();
            assert_eq!(call["model"], "fixture");
            assert_eq!(call["stream_options"]["include_usage"], true);
            assert!(call["messages"][0]["content"]
                .as_str()
                .unwrap()
                .contains("Phase: synthesis"));
            let payload: Value =
                serde_json::from_str(call["messages"][1]["content"].as_str().unwrap()).unwrap();
            let summaries = payload["summaries"].as_array().unwrap();
            assert_eq!(summaries.len(), 2);
            let split = if reduce { 100 } else { MAP_BATCH_MAX_ITEMS };
            assert_eq!(summaries[0]["paper_ids"], json!(seeds[..split]));
            assert_eq!(summaries[1]["paper_ids"], json!(seeds[split..]));
            let methods = payload["method_matrix"].as_array().unwrap();
            assert_eq!(methods.len(), if reduce { 7 } else { 2 });
            assert_eq!(methods[0]["paper"], seeds[0]);
            assert_eq!(
                methods[methods.len() - 1]["paper"],
                if reduce {
                    seeds[150].as_str()
                } else {
                    seeds[MAP_BATCH_MAX_ITEMS].as_str()
                }
            );
            let reserved = journal_rows();
            let entries = reserved.as_array().unwrap();
            assert_eq!(entries.len(), expected_count + 1);
            assert_eq!(&entries[..expected_count], original_rows);
            assert_eq!(
                entries[expected_count]["value"]["attempt_ordinal"],
                published_ordinal
            );
            assert_eq!(entries[expected_count]["value"]["phase"], "dispatch_intent");
            assert_eq!(
                entries[expected_count]["value"]["producer_id"],
                prefix[0]["value"]["producer_id"]
            );
            assert_eq!(
                entries[expected_count]["value"]["account_observed_tokens"],
                previous_tokens
            );
            let duplicate = request_with_body(server.address, "POST", &route, None, "{}");
            assert!(
                duplicate.starts_with("HTTP/1.1 202 ") && duplicate.contains("\"deduped\":true"),
                "{duplicate}"
            );
            if matches!(survey, SurveyFixture::MultiSynthesisSettlementFault) {
                sql.as_ref().unwrap().execute_fixture_sql(
                    "CREATE TRIGGER fail_multi_synthesis_settlement BEFORE UPDATE ON storage_records
                    WHEN NEW.namespace='research.runs.v1'
                    BEGIN SELECT RAISE(ABORT, 'forced multi-map synthesis settlement failure'); END",
                );
            }
            release_followup.send(()).unwrap();
            let settled = matches!(
                survey,
                SurveyFixture::MultiSynthesis | SurveyFixture::DirectMultiSynthesis
            );
            wait_survey_fixture_job(
                &query,
                &format!("research-survey-multi-synthesis:1:{task}"),
                if settled { "succeeded" } else { "failed" },
                &log,
            );
            let current = query(
                "record.get",
                json!({"namespace":"research.runs.v1","key":key}),
            );
            assert_eq!(
                current["version"],
                expected_count + 3 + usize::from(settled)
            );
            let checkpoint = &current["value"]["checkpoint"];
            assert!(checkpoint["stages"]["survey"].is_null());
            assert!(checkpoint["survey_synthesis_v1"].is_null());
            let synthesis = &checkpoint["survey_multi_synthesis_v1"];
            assert_eq!(synthesis["intent"]["paper_ids"], json!(seeds));
            let actual = journal_rows();
            if settled {
                let result = &synthesis["settlement"]["response"]["synthesis"];
                assert_survey_markdown(result, "The complete frozen corpus was surveyed.", &seeds);
                assert_eq!(result["gap_evidence_verified"], false);
                assert_bound_evidence(result, &text.replacen("Toy", "Two", 1));
                assert_public_survey_evidence(&server, task, result);
                assert_eq!(result["gap_map"]["hierarchy_summaries"], json!(summaries));
                assert_eq!(result["gap_map"]["method_matrix"], json!(methods));
                let result = actual.as_array().unwrap();
                assert_eq!(result.len(), expected_count + 2);
                assert_eq!(&result[..expected_count + 1], entries);
                assert_eq!(result[expected_count + 1]["value"]["reported_tokens"], 94);
                assert_eq!(
                    result[expected_count + 1]["value"]["account_observed_tokens"],
                    previous_tokens + 94
                );
            } else {
                assert!(synthesis["settlement"].is_null());
                assert_eq!(actual, reserved);
            }
            (settled, actual)
        } else {
            (settled, retained_rows)
        };
        resident.child.kill().unwrap();
        resident.child.wait().unwrap();
        let replay = request_with_body(server.address, "POST", &route, None, "{}");
        if (synthesize || multi_synthesis) && settled {
            // Once survey synthesis has settled on a budgeted run, POST /resume
            // advances to the ideate stage and reports a retryable 503 while
            // the resident ideate owner is stopped, leaving journal rows untouched.
            assert!(replay.starts_with("HTTP/1.1 503 "), "{replay}");
            assert!(
                replay.contains("\"code\":\"research_ideate_runtime_unavailable\""),
                "{replay}"
            );
        } else {
            assert!(
                replay.starts_with(if settled {
                    "HTTP/1.1 200 "
                } else {
                    "HTTP/1.1 409 "
                }),
                "{replay}"
            );
            if reduce && !multi_synthesis && settled {
                assert!(
                    replay.contains("\"survey_reduce\":\"recorded\""),
                    "{replay}"
                );
            }
        }
        assert_eq!(journal_rows(), retained_rows);
        if !settled {
            let detail = get(server.address, &format!("/api/v4/research/records/{task}"));
            let record = knowledge_batch_upload::json_response(&detail, 200);
            assert!(record["data"]["record"].get("survey_evidence").is_none());
            assert_eq!(record["data"]["record"]["resumable"], false);
        }
    }
    assert_eq!(
        mock.join().unwrap().accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

fn wait_survey_fixture_job(
    query: &impl Fn(&str, Value) -> Value,
    job_id: &str,
    status: &str,
    log: &Path,
) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let job = query("worker_job.get", json!({"task_id":job_id,"user_id":1}));
        if matches!(job["status"].as_str(), Some("succeeded" | "failed")) {
            assert_eq!(job["status"], status, "{job}");
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{job}: {}",
            std::fs::read_to_string(log).unwrap()
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn assert_survey_markdown(result: &Value, summary: &str, papers: &[String]) {
    let mut expected = format!(
        "{summary}\n\n### Peer comparisons (— means unknown from excerpts)\n\n\
        | Paper | Method | Mechanism | Assumptions | Tasks and baselines | Budget | Failure regime |\n\
        |---|---|---|---|---|---|---|\n"
    );
    // The mock map reports a method only for the first paper of each batch.
    for batch in papers.chunks(MAP_BATCH_MAX_ITEMS) {
        for (index, paper) in batch.iter().enumerate() {
            let method = if index == 0 { "toy" } else { "—" };
            expected.push_str(&format!(
                "| arXiv:{paper} | {method} | — | — | — | — | — |\n"
            ));
        }
    }
    assert_eq!(result["survey_md"], expected);
}

fn assert_bound_evidence(result: &Value, quote: &str) {
    let references = result["bound_evidence_refs"].as_array().unwrap();
    assert_eq!(references.len(), 1);
    let binding = &references[0];
    assert_eq!(binding["gap_index"], 0);
    let gap = &result["gap_map"]["open_gaps"][0]["gap"];
    let canonical_gap = format!("{{\"gap\": {gap}}}");
    assert_eq!(
        binding["claim_sha256"],
        format!("{:x}", Sha256::digest(canonical_gap))
    );
    let span = &binding["source_span"];
    assert_eq!(span["arxiv_id"], SEEDS[0]);
    assert_eq!(span["start"], 0);
    assert_eq!(span["end"], quote.chars().count());
    assert_eq!(span["quote"], quote);
    assert_eq!(
        span["snapshot_sha256"],
        format!("{:x}", Sha256::digest(quote))
    );
    assert_eq!(span["verification"], "snapshot_span_verified");
    assert_eq!(span["entailment"], "unverified");
}

fn request_survey_dispatch(address: SocketAddr, route: &str) -> String {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let response = request_with_body(address, "POST", route, None, "{}");
        if !response.starts_with("HTTP/1.1 503 ")
            || !response.contains("research_survey_runtime_unavailable")
            || Instant::now() >= deadline
        {
            return response;
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn assert_public_survey_evidence(server: &RunningServer, task: &str, synthesis: &Value) {
    let response = get(server.address, &format!("/api/v4/research/records/{task}"));
    let detail = knowledge_batch_upload::json_response(&response, 200);
    let record = &detail["data"]["record"];
    assert_eq!(record["task_id"], task);
    // A settled survey synthesis record is ready to resume into the ideate stage.
    assert_eq!(record["resumable"], true);
    for hidden in [
        "checkpoint",
        "request",
        "settlement",
        "response",
        "survey_md",
    ] {
        assert!(record.get(hidden).is_none(), "{hidden}: {record}");
    }
    let evidence = &record["survey_evidence"];
    assert_eq!(evidence["status"], "semantic_assessment_pending");
    assert_eq!(evidence["references"].as_array().unwrap().len(), 1);
    let public = &evidence["references"][0];
    let bound = &synthesis["bound_evidence_refs"][0];
    assert_eq!(public["gap_index"], bound["gap_index"]);
    assert_eq!(public["gap"], synthesis["gap_map"]["open_gaps"][0]["gap"]);
    assert_eq!(public["claim_sha256"], bound["claim_sha256"]);
    assert_eq!(public["source_span"], bound["source_span"]);
    let listed = get(server.address, "/api/v4/research/records");
    let index = knowledge_batch_upload::json_response(&listed, 200);
    let summary = index["data"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["task_id"] == task)
        .unwrap();
    assert!(summary.get("survey_evidence").is_none());
}

fn assert_other_owner_cannot_read_survey_evidence(
    sql: &manual_compaction_sql::Sidecar,
    task: &str,
) {
    knowledge_batch_upload::seed_other(|operation, body, id| sql.seed(operation, body, id));
    let other = start_server_at_connection(
        scratch("research-evidence-other-owner"),
        json!({"host":"127.0.0.1","port":sql.authority.port,"token":TOKEN,
            "backend":"sqlite","protocol":"storage.v1","ownerId":2}),
        |_, cmd| {
            cmd.env("TOFUDB_OWNER_ID", "2")
                .env("TOFU_AUTH_MODE", "multi-user");
        },
    );
    let response = request_with_token(
        other.address,
        "GET",
        &format!("/api/v4/research/records/{task}"),
        Some(knowledge_batch_upload::OTHER_KEY),
    );
    let detail = knowledge_batch_upload::json_response(&response, 200);
    assert!(detail["data"]["record"].is_null(), "{detail}");
}

fn survey_resume_hint(address: SocketAddr, task: &str) -> bool {
    let detail = get(address, &format!("/api/v4/research/records/{task}"));
    knowledge_batch_upload::json_response(&detail, 200)["data"]["record"]["resumable"]
        .as_bool()
        .unwrap_or_else(|| panic!("missing Survey resume hint: {detail}"))
}

fn wait_for_survey_resume_ready(address: SocketAddr, task: &str) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if survey_resume_hint(address, task) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "Survey did not offer resume for {task}"
        );
        thread::sleep(Duration::from_millis(20));
    }
}
