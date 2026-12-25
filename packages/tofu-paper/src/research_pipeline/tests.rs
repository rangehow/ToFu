use super::*;

#[test]
fn method_excerpt_prefers_method_heading() {
    let text = "Abstract text about things.\n\n1 Introduction\nHello world intro.\n\n3 Method\nWe propose a cache.\nMore method details follow here.";
    let excerpt = method_excerpt(text, 80);
    assert!(excerpt.contains("Method"), "excerpt={excerpt}");
    assert!(excerpt.contains("We propose a cache"), "excerpt={excerpt}");
}

#[test]
fn judge_prompt_includes_method_excerpt_when_present() {
    let idea = json!({"title":"T","core_mechanism":"new mech"});
    let prior = json!({"retrieved":[{"arxiv_id":"2401.00001","title":"Neigh","summary":"abs","method_excerpt":"METHODBODY"}]});
    let prompt = judge_evidence_prompt(&idea, &prior, None);
    assert!(
        prompt.contains("method excerpt: METHODBODY"),
        "prompt={prompt}"
    );
    let prior2 = json!({"retrieved":[{"arxiv_id":"2401.00001","title":"Neigh","summary":"abs"}]});
    let prompt2 = judge_evidence_prompt(&idea, &prior2, None);
    assert!(!prompt2.contains("method excerpt"), "prompt={prompt2}");
}

#[test]
fn sanitize_query_keeps_arxiv_dot_strips_stars() {
    let q = sanitize_retrieval_query(Some("KV *cache* (2502.09992). attention!"), 160);
    assert_eq!(q, "KV cache 2502.09992 attention");
}

#[test]
fn split_identity_domain_separates_shared_domain() {
    let res = split_identity_domain(&[
        "predictive delta kv cache".into(),
        "quantum entanglement kv cache".into(),
    ]);
    assert_eq!(res[0]["identity"], json!(["predictive", "delta"]));
    assert_eq!(res[0]["domain"], json!(["kv", "cache"]));
}

#[test]
fn video_slice_and_timeline_enforce_duration_clamping_text_fidelity_and_continuity() {
    let src = "First sentence explains caching. \
        Second sentence introduces adaptive eviction! \
        Third sentence reports a 2.4x gain?";
    let beats = slice_abstract_beats(src, 3, "en");
    assert_eq!(beats.len(), 3);
    assert_eq!(beats[0]["text"], "First sentence explains caching.");
    assert_eq!(
        beats[1]["text"],
        "Second sentence introduces adaptive eviction!"
    );
    assert_eq!(beats[2]["text"], "Third sentence reports a 2.4x gain?");
    assert!(beats
        .iter()
        .all(|b| b["text"].as_str().unwrap().chars().count() <= BEAT_CHAR_BUDGET));

    // Long sentences exceeding BEAT_CHAR_BUDGET are bounded cleanly without panicking.
    let long_beats = slice_abstract_beats(
        "A very long opening sentence with many extra technical words that deliberately exceeds the beat character budget.",
        1,
        "en",
    );
    assert_eq!(long_beats.len(), 1);
    assert!(long_beats[0]["text"].as_str().unwrap().chars().count() <= BEAT_CHAR_BUDGET);

    // Short beat clamps up to MIN_SCENE_S; longer beat scales linearly at chars / CHARS_PER_SECOND.
    let custom_beats = vec![
        json!({"text": "Short.", "on_screen": "Slide 1", "visual": "diagram", "assets": ["fig1.png"]}),
        json!({"text": "A".repeat(45), "on_screen": "Slide 2", "visual": "chart", "assets": []}),
        json!({"text": "B".repeat(30), "on_screen": "Slide 3", "visual": "table", "assets": []}),
    ];
    let scenes = video_timeline(&custom_beats, 5.0, 4.0, 12.0).unwrap();
    assert_eq!(scenes.len(), 3);
    assert_eq!(scenes[0]["id"], "scene-001");
    assert_eq!(scenes[0]["start"], 0.0);
    assert_eq!(scenes[0]["end"], 4.0); // 6 / 5.0 = 1.2 -> clamped to min_scene_s = 4.0
    assert_eq!(scenes[0]["text"], "Short.");
    assert_eq!(scenes[0]["on_screen"], "Slide 1");
    assert_eq!(scenes[0]["assets"], json!(["fig1.png"]));

    assert_eq!(scenes[1]["id"], "scene-002");
    assert_eq!(scenes[1]["start"], 4.0);
    assert_eq!(scenes[1]["end"], 13.0); // 45 / 5.0 = 9.0s -> 4.0 + 9.0 = 13.0
    assert_eq!(scenes[1]["text"], "A".repeat(45));

    assert_eq!(scenes[2]["id"], "scene-003");
    assert_eq!(scenes[2]["start"], 13.0);
    assert_eq!(scenes[2]["end"], 19.0); // 30 / 5.0 = 6.0s -> 13.0 + 6.0 = 19.0
    for pair in scenes.windows(2) {
        assert_eq!(pair[0]["end"], pair[1]["start"]);
    }

    // Beat reaching or exceeding max_scene_s ceiling fails closed with ValueError.
    let over_ceiling =
        video_timeline(&[json!({"text": "X".repeat(60)})], 5.0, 4.0, 12.0).unwrap_err();
    assert_eq!(over_ceiling.error_type, "ValueError");
    assert!(
        over_ceiling
            .message
            .contains("beat 1 needs 12.0s (> 12s ceiling)"),
        "{}",
        over_ceiling.message
    );

    // Non-object beat entry fails closed with ValueError.
    let bad_beat = video_timeline(&[json!("not-an-object")], 5.0, 4.0, 12.0).unwrap_err();
    assert_eq!(bad_beat.error_type, "ValueError");
    assert_eq!(bad_beat.message, "beat must be an object");

    // Blank/whitespace input produces zero beats.
    assert!(slice_abstract_beats("   \n\n  ", 3, "en").is_empty());
}

#[test]
fn verify_gap_map_three_tier_classification() {
    let gap_map = json!({
        "clusters": [{"name": "C1", "papers": ["2501.00001v2", "2501.00002", "9999.99999"]}],
        "method_matrix": [
            {"paper": "2501.00001", "method": "A"},
            {"paper": "9999.99999", "method": "Hallucinated"},
        ],
        "open_gaps": [
            {"id": "gap_1", "gap": "Valid", "evidence": ["2501.00001", "2501.00002"]},
            {"id": "gap_2", "gap": "Halluc", "evidence": ["9999.99999"]},
        ],
    });
    let res = verify_gap_map_against_library(&json!({
        "gap_map": gap_map,
        "lib_ids": ["2501.00001"],
        "ground_results": {"2501.00002": true, "9999.99999": false},
    }))
    .unwrap();
    let gm = &res["gap_map"];
    assert_eq!(res["dropped_gaps"], 1);
    assert_eq!(gm["open_gaps"].as_array().unwrap().len(), 1);
    assert_eq!(gm["missing_ids"], json!(["2501.00002"]));
    assert_eq!(gm["stripped_ids"], json!(["9999.99999"]));
    assert_eq!(gm["open_gaps"][0]["library_evidence_count"], 1);
    assert_eq!(gm["open_gaps"][0]["grounded_evidence_count"], 1);
    assert_eq!(gm["method_matrix"].as_array().unwrap().len(), 1);
}

#[test]
fn ideation_and_prosecution_share_the_survey_boundary_and_decisive_test() {
    let gap = json!({"id":"gap","scoped_claim":"only on repeated inputs",
        "closest_work":"pooling","unknowns":"generalization","falsifier":"equal loss",
        "counterevidence":"strong control","consequence":"lost retrievals"});
    let built = build_ideate_generation_messages(&json!({"direction":"cache",
        "open_gaps":{"open_gaps":[gap]}}))
    .unwrap();
    let judge = judge_evidence_prompt(&json!({}), &json!({}), Some(&gap));
    for field in [
        "scoped_claim",
        "closest_work",
        "unknowns",
        "falsifier",
        "counterevidence",
        "consequence",
    ] {
        let value = gap[field].as_str().unwrap();
        assert!(built["messages"][1]["content"]
            .as_str()
            .unwrap()
            .contains(value));
        assert!(judge.contains(value));
    }
}

#[test]
fn ideate_ladder_and_verdict_settlement() {
    let ladder = plan_novelty_retrieval_ladder(&json!({
        "idea": {"title": "Predictive Delta KV Cache", "prior_art": ["2501.00001v2"]},
        "batch_terms": [
            "sparse routing kv cache",
            "quantized attention kv cache",
            "sliding window kv cache"
        ],
        "excluded_ids": ["2501.00009"],
    }))
    .unwrap();
    assert_eq!(ladder["attempts"][0]["mode"], "fielded_t1");
    assert_eq!(ladder["self_reported_ids"], json!(["2501.00001"]));

    let settled = settle_ideate_verdicts(&json!({
        "direction": "KV cache",
        "lang": "en",
        "threshold": 4.0,
        "raw_count": 1,
        "truncated_ideas": 0,
        "overflow_audit": [],
        "rejected_indexed": [],
        "prepared_verdicts": [{
            "raw_index": 0,
            "idea": {"title": "Idea 1", "linked_gap_id": "gap_1"},
            "prior_set": {
                "retrieved_ids": ["2501.00001"],
                "self_reported_ids": [],
                "novelty_basis": "retrieved",
                "retrieval_query": "kv cache",
                "query_source": "fallback",
                "query_mode": "fielded_t1",
            },
            "gap": {"id": "gap_1", "low_confidence": true},
            "prior_art_dropped": 0,
            "verdict": {
                "scores": {"novelty": 5, "falsifiability": 5, "mechanism_depth": 5, "value": 5},
                "overall": 5.0,
                "closest_neighbor": "2501.00001v1",
            },
        }],
        "usage": {},
    }))
    .unwrap();
    assert_eq!(settled["gate_reached"], "accepted");
    assert_eq!(settled["accepted"][0]["scores"]["value"], 4);
    assert_eq!(settled["accepted"][0]["overall"], 4.75);
}

#[test]
fn bound_and_timeline_abstract_beats_honors_caller_max_scene_s_and_chars_per_second() {
    let beats = vec![json!({
        "text": "Our method improves long-context retrieval accuracy while cutting latency in half across all benchmarks.",
        "on_screen": "Key gain",
        "visual": "chart",
    })];
    // Tight caller pacing (max_scene_s=5.0, chars_per_second=3.0 => < 15 chars per scene)
    // previously ignored parameters and failed inside `video_timeline`.
    let scenes = bound_and_timeline_abstract_beats(&beats, 12, 40, 3.0, 1.0, 5.0, "en")
        .expect("caller max_scene_s and chars_per_second must govern beat splitting");
    assert!(scenes.len() > 1, "long beat must be split: {scenes:?}");
    for scene in &scenes {
        let dur = scene["end"].as_f64().unwrap() - scene["start"].as_f64().unwrap();
        assert!(
            dur < 5.0,
            "scene duration {dur}s must stay below caller max_scene_s=5.0: {scene}"
        );
    }
}
