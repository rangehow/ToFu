use super::*;
use crate::research_discovery::PublicationEvidence;
use sha2::{Digest, Sha256};

fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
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
) -> Value {
    json!({
        "version":1,
        "key":format!("{prefix}{ordinal:020}-{}", if phase=="dispatch_intent" {"dispatch_intent"} else {"terminal"}),
        "value":{
            "schema_version":1,"binding_sha256":binding,"producer_id":producer,
            "attempt_ordinal":ordinal,"attempt_task_id":task_id,"phase":phase,
            "usage_complete":phase=="settled","reserved_tokens":reserved,
            "reported_tokens":reported,"account_observed_tokens":observed
        }
    })
}

fn usage(total: u64) -> Value {
    json!({"total_tokens":total,"prompt_tokens":total-1,"completion_tokens":1,"calls":1})
}

#[test]
fn full_lifecycle_continues_survey_journal_and_finalizes() {
    let owner = 7u64;
    let producer = "3".repeat(32);
    let request = BirthRequest {
        direction: "Fixture direction".into(),
        lang: "en".into(),
        n_ideas: 3,
        seed_arxiv_ids: vec![
            "2401.00001".into(),
            "2401.00002".into(),
            "2401.00003".into(),
        ],
        conversation_id: "conversation".into(),
        source_tool: "0".repeat(64),
        model: "fixture-model".into(),
        primary_judges: 2,
        discovery: None,
    };
    let task = birth::task_id(&request);
    let rows = json!(request
        .seed_arxiv_ids
        .iter()
        .map(|id| json!({
            "arxivId":id,"id":format!("paper-{id}"),"paperHash":format!("hash-{id}"),
            "parsedTextSha256":"a".repeat(64),"parsedTextLength":1000,
            "parserVersion":"native_pdf_parser","updatedAt":123
        }))
        .collect::<Vec<_>>());
    let inputs = birth::inputs(&request.seed_arxiv_ids, &rows).unwrap();
    let (mut run, budget) = birth::record(owner, &request, inputs, 1_700_000_000_000, hash);
    assert!(birth::finish_harvest(
        &mut run,
        &request,
        &rows,
        1_700_000_000_100
    ));
    let binding = run["checkpoint"][PLAN]["budget_binding_digest"]
        .as_str()
        .unwrap()
        .to_owned();

    let map_intent = json!({
        "request_sha256":"1".repeat(64),"evidence_sha256":"2".repeat(64),
        "paper_ids":request.seed_arxiv_ids,"nonce":producer,"reserved_tokens":4000
    });
    let map_summary = json!({
        "summary":{"paper_ids":request.seed_arxiv_ids,"summary":"s","support":"s","counterevidence":"c"},
        "matrix":[]
    });
    let map_settlement = json!({
        "request_sha256":"1".repeat(64),"nonce":producer,"model":"fixture-model",
        "usage":usage(178),"response":{"map_summary":map_summary}
    });
    run["checkpoint"]["survey_map_v1"] = json!({"intent":map_intent,"settlement":map_settlement});
    let synth_intent = json!({
        "request_sha256":"4".repeat(64),"evidence_sha256":"6".repeat(64),
        "paper_ids":request.seed_arxiv_ids,"nonce":"5".repeat(32),"reserved_tokens":4000
    });
    let synthesis = json!({
        "survey_md":"Survey text",
        "gap_map":{"open_gaps":[{"id":"gap-1","gap":"Open problem","why_open":"w","evidence":["2401.00001"]}]}
    });
    let synth_settlement = json!({
        "request_sha256":"4".repeat(64),"nonce":"5".repeat(32),"model":"fixture-model",
        "usage":usage(322),"response":{"synthesis":synthesis}
    });
    run["checkpoint"]["survey_synthesis_v1"] =
        json!({"intent":synth_intent,"settlement":synth_settlement});

    let prefix = format!("{owner}:{}-", hash(task.as_bytes()));
    let mut rows_journal = vec![
        journal_row(
            &prefix,
            1,
            "dispatch_intent",
            &producer,
            "research-survey-map:a",
            4000,
            0,
            0,
            &binding,
        ),
        journal_row(
            &prefix,
            1,
            "settled",
            &producer,
            "research-survey-map:a",
            4000,
            178,
            178,
            &binding,
        ),
        journal_row(
            &prefix,
            2,
            "dispatch_intent",
            &producer,
            "research-survey-synthesis:b",
            4000,
            0,
            178,
            &binding,
        ),
        journal_row(
            &prefix,
            2,
            "settled",
            &producer,
            "research-survey-synthesis:b",
            4000,
            322,
            500,
            &binding,
        ),
    ];

    let reload = |run: &Value, rows: &[Value]| -> IdeateLedger {
        let mut ledger = IdeateLedger::load(owner, &task, run, &budget, hash).unwrap();
        for row in rows {
            ledger.observe(row).unwrap();
        }
        ledger
    };
    let store = |run: &mut Value, state: &IdeateState| {
        run["checkpoint"][STATE] = serde_json::to_value(state).unwrap();
    };

    let (state, write, _) = reload(&run, &rows_journal)
        .transition(
            DispatchCommand {
                version: 2,
                producer_id: producer.clone(),
                transition: Transition::ReserveGenerate(ReserveCall {
                    request_digest: "a".repeat(64),
                    nonce: "b".repeat(32),
                    reserved_tokens: 9000,
                }),
            },
            0,
        )
        .unwrap();
    let write = write.unwrap();
    assert_eq!(write.ordinal, 3);
    assert_eq!(write.value["producer_id"], producer);
    rows_journal.push(json!({"version":1,"key":write.key(&prefix),"value":write.value}));
    store(&mut run, &state);

    let generation_response = json!({"ideas":[
        {"title":"Candidate one","linked_gap_id":"gap-1"},
        {"title":"Candidate two","linked_gap_id":"gap-1"}
    ]});
    let (state, write, _) = reload(&run, &rows_journal)
        .transition(
            DispatchCommand {
                version: 3,
                producer_id: producer.clone(),
                transition: Transition::SettleGenerate(SettleCall {
                    request_digest: "a".repeat(64),
                    nonce: "b".repeat(32),
                    attempt_ordinal: 3,
                    model: "fixture-model".into(),
                    response: generation_response,
                    usage: usage(1000),
                }),
            },
            0,
        )
        .unwrap();
    let write = write.unwrap();
    rows_journal.push(json!({"version":1,"key":write.key(&prefix),"value":write.value}));
    store(&mut run, &state);

    let judge_response = json!({
        "mechanism_delta":"mechanism-level","closest_neighbor":"2401.00001",
        "scores":{"novelty":4,"falsifiability":4,"mechanism_depth":4,"value":4},
        "justifications":{},"verdict":"novel","prior_set":{"retrieved_ids":["2401.00001"]}
    });
    for (slot, ordinal, response, tokens) in [
        (1u8, 4u64, judge_response.clone(), 200u64),
        (2u8, 5u64, json!({"unusable_response":"not json"}), 150u64),
    ] {
        let (state, write, _) = reload(&run, &rows_journal)
            .transition(
                DispatchCommand {
                    version: 4,
                    producer_id: producer.clone(),
                    transition: Transition::ReserveJudge(ReserveJudgeCall {
                        slot,
                        call: ReserveCall {
                            request_digest: format!("{slot}").repeat(64),
                            nonce: "c".repeat(32),
                            reserved_tokens: 2000,
                        },
                    }),
                },
                0,
            )
            .unwrap();
        let write = write.unwrap();
        assert_eq!(write.ordinal, ordinal);
        rows_journal.push(json!({"version":1,"key":write.key(&prefix),"value":write.value}));
        store(&mut run, &state);
        let (state, write, _) = reload(&run, &rows_journal)
            .transition(
                DispatchCommand {
                    version: 5,
                    producer_id: producer.clone(),
                    transition: Transition::SettleJudge(SettleJudgeCall {
                        slot,
                        settle: SettleCall {
                            request_digest: format!("{slot}").repeat(64),
                            nonce: "c".repeat(32),
                            attempt_ordinal: ordinal,
                            model: "fixture-model".into(),
                            response,
                            usage: usage(tokens),
                        },
                    }),
                },
                0,
            )
            .unwrap();
        let write = write.unwrap();
        rows_journal.push(json!({"version":1,"key":write.key(&prefix),"value":write.value}));
        store(&mut run, &state);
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
    let (state, write, finalize) = reload(&run, &rows_journal)
        .transition(
            DispatchCommand {
                version: 6,
                producer_id: producer.clone(),
                transition: Transition::Finalize(FinalizeCall {
                    ideate_artifact: artifact,
                }),
            },
            0,
        )
        .unwrap();
    assert!(write.is_none());
    let finalize = finalize.unwrap();
    assert_eq!(
        finalize.survey_stage["artifact"]["usage"]["total_tokens"],
        500
    );
    assert_eq!(
        finalize.survey_stage["artifact"]["survey_md"],
        "Survey text"
    );
    assert_eq!(finalize.evaluation_plan["previous_attempt_ordinal"], 5);
    assert!(apply_finalize(
        &mut run,
        &task,
        &state,
        &finalize,
        1_700_000_000_200
    ));

    let evidence = PublicationEvidence::from_ideation(&run, 1850, hash).expect("ideation evidence");
    assert_eq!(evidence.total_tokens, 1850);
}
