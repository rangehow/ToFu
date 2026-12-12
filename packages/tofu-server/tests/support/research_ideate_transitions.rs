//! Drive the ideate dispatch protocol through both real storage authorities:
//! birth -> harvest -> settled survey journal prefix -> generation/judge
//! reserve/settle -> finalize materializes survey+ideate stages and freezes
//! the evaluation plan. This exercises the production record.put protocol,
//! worker-claim fencing, journal accounting and index CAS in storage.

use super::*;
use sha2::{Digest, Sha256};
use tofu_contracts::research_discovery::{PublicationEvidence, BUDGETS, JOURNAL, RUNS};
use tofu_contracts::research_discovery_birth::{self as birth, BirthRequest, INDEX, PLAN};
use tofu_contracts::research_ideate::{self as ideate, DispatchCommand};
use tofu_storage_client::{read_connection_file, KnownCredentialRedactor, StorageV2Client};

#[test]
fn sqlite_ideate_transitions_finalize_through_storage() {
    verify(true);
}

#[test]
#[ignore = "requires TOFUDB_CERTIFICATION_BIN to name the standalone native authority"]
fn native_ideate_transitions_finalize_through_storage() {
    verify(false);
}

fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn usage(total: u64) -> Value {
    json!({"total_tokens":total,"prompt_tokens":total-1,"completion_tokens":1,"calls":1})
}

fn journal_row(
    prefix: &str,
    ordinal: u64,
    phase: &str,
    producer: &str,
    task_id: &str,
    reserved: u64,
    reported: u64,
    observed: u64,
    binding: &str,
) -> (String, Value) {
    let key_phase = if phase == "dispatch_intent" {
        "dispatch_intent"
    } else {
        "terminal"
    };
    (
        format!("{prefix}{ordinal:020}-{key_phase}"),
        json!({
            "schema_version":1,"binding_sha256":binding,"producer_id":producer,
            "attempt_ordinal":ordinal,"attempt_task_id":task_id,"phase":phase,
            "usage_complete":phase=="settled","reserved_tokens":reserved,
            "reported_tokens":reported,"account_observed_tokens":observed
        }),
    )
}

fn verify(sqlite: bool) {
    use tofu_storage_client::StorageV2Client as Client;

    let root = scratch(if sqlite {
        "research-ideate-transitions-sql"
    } else {
        "research-ideate-transitions-native"
    });
    let sidecar = sqlite.then(|| manual_compaction_sql::Sidecar::start(&root));
    let native = (!sqlite).then(|| start_native_authority(&root, false));
    let connection = if let Some(sidecar) = &sidecar {
        json!({"host":"127.0.0.1","port":sidecar.authority.port,"token":TOKEN,
            "backend":"sqlite","protocol":"storage.v1","ownerId":1})
    } else {
        json!({"host":"127.0.0.1","port":native.as_ref().unwrap().address.port(),
            "token":TOKEN,"tenantId":1,"ownerId":1})
    };
    let config = root.join("research-storage.json");
    std::fs::write(&config, connection.to_string()).unwrap();
    let storage: Client = StorageV2Client::new(read_connection_file(&config).unwrap()).unwrap();
    storage.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));

    let owner = 1u64;
    let producer = "3".repeat(32);
    let seeds = vec![
        "2401.00001".to_string(),
        "2401.00002".to_string(),
        "2401.00003".to_string(),
    ];
    let texts: Vec<String> = seeds
        .iter()
        .map(|seed| format!("Parsed full text for paper {seed} with enough content."))
        .collect();
    let now_ms = 1_700_000_000_000u64;

    // Ingest the seed papers into the library.
    let mut input_rows = Vec::new();
    for (index, (seed, text)) in seeds.iter().zip(&texts).enumerate() {
        let paper_id = format!("paper-{index}");
        let paper_hash = hash(seed.as_bytes());
        let payload = json!({
            "user_id":owner,"id":paper_id,"title":format!("Paper {seed}"),
            "pdf_url":format!("https://arxiv.org/pdf/{seed}"),
            "pdf_filename":format!("{paper_id}.pdf"),"paper_hash":paper_hash,
            "arxiv_id":seed,"parsed_text":text,"parser_version":"native_pdf_parser",
            "qa_history":"[]","images":"[]","babel_cache":"{}",
            "page_count":3,"folder_id":"","created_at":now_ms - 1000,"updated_at":now_ms - 1000
        });
        let saved = storage
            .command(
                "paper.library.put",
                payload.as_object(),
                Some(&format!("ideate-fixture-paper-{index}")),
                None,
            )
            .unwrap();
        assert_eq!(saved["saved"], true, "library put failed: {saved}");
        input_rows.push(json!({
            "arxivId":seed,"id":paper_id,"paperHash":paper_hash,
            "parsedTextSha256":hash(text.as_bytes()),
            "parsedTextLength":text.chars().count(),
            "parserVersion":"native_pdf_parser","updatedAt":now_ms - 1000
        }));
    }

    let request = BirthRequest {
        direction: "Fixture direction".into(),
        lang: "en".into(),
        n_ideas: 3,
        seed_arxiv_ids: seeds.clone(),
        conversation_id: "conversation".into(),
        source_tool: "0".repeat(64),
        model: "fixture".into(),
        primary_judges: 2,
        discovery: None,
    };
    let task = birth::task_id(&request);
    let run_key = format!("{owner}:{task}");
    let inputs = birth::inputs(&seeds, &Value::Array(input_rows)).unwrap();
    let (mut run, budget) = birth::record(owner, &request, inputs, now_ms, hash);
    let rows_value = json!(seeds
        .iter()
        .enumerate()
        .map(|(index, seed)| json!({
            "arxivId":seed,"id":format!("paper-{index}"),"paperHash":hash(seed.as_bytes()),
            "parsedTextSha256":hash(texts[index].as_bytes()),
            "parsedTextLength":texts[index].chars().count(),
            "parserVersion":"native_pdf_parser","updatedAt":now_ms - 1000
        }))
        .collect::<Vec<_>>());
    assert!(birth::finish_harvest(
        &mut run,
        &request,
        &rows_value,
        now_ms + 100
    ));

    // Settled Survey map + synthesis (single complete batch) states.
    let map_intent = json!({
        "request_sha256":"1".repeat(64),"evidence_sha256":"2".repeat(64),
        "paper_ids":seeds,"nonce":producer,"reserved_tokens":4000
    });
    let map_settlement = json!({
        "request_sha256":"1".repeat(64),"nonce":producer,"model":"fixture",
        "usage":usage(178),
        "response":{"map_summary":{
            "summary":{"paper_ids":seeds,"summary":"s","support":"s","counterevidence":"c"},
            "matrix":[]
        }}
    });
    run["checkpoint"]["survey_map_v1"] = json!({"intent":map_intent,"settlement":map_settlement});
    let synth_intent = json!({
        "request_sha256":"4".repeat(64),"evidence_sha256":"6".repeat(64),
        "paper_ids":seeds,"nonce":"5".repeat(32),"reserved_tokens":4000
    });
    let synth_settlement = json!({
        "request_sha256":"4".repeat(64),"nonce":"5".repeat(32),"model":"fixture",
        "usage":usage(322),
        "response":{"synthesis":{
            "survey_md":"Survey text",
            "gap_map":{"open_gaps":[{"id":"gap-1","gap":"Open problem","why_open":"w","evidence":[seeds[0]]}]}
        }}
    });
    run["checkpoint"]["survey_synthesis_v1"] =
        json!({"intent":synth_intent,"settlement":synth_settlement});

    let binding = run["checkpoint"][PLAN]["budget_binding_digest"]
        .as_str()
        .unwrap()
        .to_owned();
    let budget_key = format!("{owner}:{}", hash(task.as_bytes()));
    let prefix = format!("{budget_key}-");
    let put_record = |namespace: &str, key: &str, value: Value, expected: u64, cmd: &str| {
        let payload = json!({"namespace":namespace,"key":key,"user_id":owner,
            "value":value,"expected_version":expected});
        if let Some(sidecar) = &sidecar {
            // Generic fixture records seed below the verified-transport gate;
            // protocol transitions further down still use the real command path.
            sidecar.seed("record.put", payload, cmd);
            return;
        }
        if let Err(error) = storage.command("record.put", payload.as_object(), Some(cmd), None) {
            panic!("put {namespace}:{key} failed: {}", error.message);
        }
    };
    put_record(RUNS, &run_key, run.clone(), 0, "ideate-fixture-run");
    let index_key = birth::index_key(owner, &task, &run).unwrap();
    put_record(
        INDEX,
        &index_key,
        birth::index(&run),
        0,
        "ideate-fixture-index",
    );
    put_record(BUDGETS, &budget_key, budget, 0, "ideate-fixture-budget");
    for (ordinal, phase, task_id, reserved, reported, observed) in [
        (
            1u64,
            "dispatch_intent",
            "research-survey-map:a",
            4000u64,
            0u64,
            0u64,
        ),
        (1, "settled", "research-survey-map:a", 4000, 178, 178),
        (
            2,
            "dispatch_intent",
            "research-survey-synthesis:b",
            4000,
            0,
            178,
        ),
        (2, "settled", "research-survey-synthesis:b", 4000, 322, 500),
    ] {
        let (key, value) = journal_row(
            &prefix, ordinal, phase, &producer, task_id, reserved, reported, observed, &binding,
        );
        put_record(
            JOURNAL,
            &key,
            value,
            0,
            &format!("ideate-fixture-journal-{ordinal}-{phase}"),
        );
    }

    // Enqueue + claim the ideate job through the real worker queue.
    let job_id = ideate::ideate_job_id(owner, &task);
    let enqueue = json!({"task_id":job_id,"user_id":owner,"task_kind":ideate::JOB_KIND,
        "idempotency_key":job_id,"now_ms":now_ms + 200,
        "payload":{"researchTaskId":task}});
    let queued = storage
        .command(
            "worker_job.enqueue",
            enqueue.as_object(),
            Some("ideate-fixture-enqueue"),
            None,
        )
        .unwrap();
    assert_eq!(queued["job"]["taskId"], job_id, "{queued}");
    let claim_payload = json!({"worker_id":"ideate-test-worker","task_kinds":[ideate::JOB_KIND],
        "now_ms":now_ms + 300,"lease_ms":120000,"retain_claim":true});
    let claimed = storage
        .command(
            "worker_job.claim_next",
            claim_payload.as_object(),
            Some("ideate-fixture-claim"),
            None,
        )
        .unwrap();
    let worker_claim = json!({
        "worker_id":claimed["claimOwner"].as_str().unwrap_or("ideate-test-worker"),
        "fencing_token":claimed["fencingToken"].as_u64().expect("claim fencing token")
    });

    let get_run = || {
        let payload = json!({"namespace":RUNS,"key":run_key,"user_id":owner});
        storage
            .query("record.get", payload.as_object(), None, None)
            .unwrap()
    };
    let mut sequence = 0u64;
    let mut transition = |transition: Value| {
        let row = get_run();
        let version = row["version"].as_u64().expect("run version");
        sequence += 1;
        let command = DispatchCommand {
            version,
            producer_id: producer.clone(),
            transition: serde_json::from_value(transition).unwrap(),
        };
        let payload = json!({"namespace":RUNS,"key":run_key,"user_id":owner,
            "expected_version":ideate::PROTOCOL,"worker_claim":worker_claim,
            "research_ideate":serde_json::to_value(&command).unwrap()});
        let cmd = format!("ideate-fixture-transition-{sequence}");
        storage
            .command("record.put", payload.as_object(), Some(&cmd), None)
            .unwrap_or_else(|error| panic!("ideate transition failed: {}", error.message))
    };

    let receipt = transition(json!({"reserve_generate":{
        "request_digest":"a".repeat(64),"nonce":"b".repeat(32),"reserved_tokens":9000
    }}));
    assert_eq!(receipt["attempt_ordinal"], 3, "{receipt}");
    let receipt = transition(json!({"settle_generate":{
        "request_digest":"a".repeat(64),"nonce":"b".repeat(32),"attempt_ordinal":3,
        "model":"fixture",
        "response":{"ideas":[
            {"title":"Candidate one","linked_gap_id":"gap-1"},
            {"title":"Candidate two","linked_gap_id":"gap-1"}
        ]},
        "usage":usage(1000)
    }}));
    assert_eq!(receipt["attempt_ordinal"], 3, "{receipt}");

    let judge_response = json!({
        "mechanism_delta":"mechanism-level","closest_neighbor":seeds[0],
        "scores":{"novelty":4,"falsifiability":4,"mechanism_depth":4,"value":4},
        "justifications":{},"verdict":"novel"
    });
    for (slot, ordinal, response, tokens) in [
        (1u64, 4u64, judge_response.clone(), 200u64),
        (2, 5, json!({"unusable_response":"not json"}), 150),
    ] {
        let receipt = transition(json!({"reserve_judge":{
            "slot":slot,"request_digest":format!("{slot}").repeat(64),
            "nonce":"c".repeat(32),"reserved_tokens":2000
        }}));
        assert_eq!(receipt["attempt_ordinal"], ordinal, "{receipt}");
        let receipt = transition(json!({"settle_judge":{
            "slot":slot,"request_digest":format!("{slot}").repeat(64),
            "nonce":"c".repeat(32),"attempt_ordinal":ordinal,"model":"fixture",
            "response":response,"usage":usage(tokens)
        }}));
        assert_eq!(receipt["attempt_ordinal"], ordinal, "{receipt}");
    }

    let artifact = json!({
        "accepted":[{
            "title":"Candidate one","linked_gap_id":"gap-1",
            "scores":{"novelty":4,"falsifiability":4,"mechanism_depth":4,"value":4},
            "overall":4.0
        }],
        "rejected":[{"title":"Candidate two","reject_stage":"rubric"}],
        "threshold":4.0,"gate_reached":"accepted",
        "usage":{"prompt_tokens":1347,"completion_tokens":3,"total_tokens":1350,"calls":3}
    });
    let receipt = transition(json!({"finalize":{"ideate_artifact":artifact.clone()}}));
    assert_eq!(receipt["changed"], true, "{receipt}");

    let final_row = get_run();
    let final_run = &final_row["value"];
    assert_eq!(
        final_run["checkpoint"]["stages"]["survey"]["artifact"]["survey_md"],
        "Survey text"
    );
    assert_eq!(
        final_run["checkpoint"]["stages"]["survey"]["artifact"]["usage"]["total_tokens"],
        500
    );
    assert_eq!(
        final_run["checkpoint"]["stages"]["ideate"]["artifact"]["accepted"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        final_run["checkpoint"]["evaluation_plan_v1"]["previous_attempt_ordinal"],
        5
    );
    assert_eq!(final_run["research_progress"]["stage"], "ideate");
    assert_eq!(final_run["research_progress"]["activity"], "stage_done");
    let evidence = PublicationEvidence::from_ideation(final_run, 1850, hash)
        .expect("publication evidence binds after storage finalize");
    assert_eq!(evidence.total_tokens, 1850);

    // A second finalize is refused: the stage frontier has moved.
    let row = get_run();
    let version = row["version"].as_u64().unwrap();
    let command = DispatchCommand {
        version,
        producer_id: producer.clone(),
        transition: serde_json::from_value(json!({"finalize":{"ideate_artifact":artifact}}))
            .unwrap(),
    };
    let payload = json!({"namespace":RUNS,"key":run_key,"user_id":owner,
        "expected_version":ideate::PROTOCOL,"worker_claim":worker_claim,
        "research_ideate":serde_json::to_value(&command).unwrap()});
    let rejected = storage.command(
        "record.put",
        payload.as_object(),
        Some("ideate-fixture-refinalize"),
        None,
    );
    assert!(
        rejected.is_err(),
        "second finalize must be refused: {rejected:?}"
    );
}
