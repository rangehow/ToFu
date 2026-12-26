#[test]
#[cfg(unix)]
fn venue_sources_refuse_aliases_even_when_the_target_is_inside_the_task() {
    let task = tempfile::tempdir().unwrap();
    let root = task.path();
    std::fs::create_dir(root.join("venue_kit")).unwrap();
    std::fs::write(root.join("venue_kit/style.sty"), "known style").unwrap();
    assert_eq!(
        read_snapshot_member(root, Path::new("venue_kit/style.sty")).unwrap(),
        b"known style"
    );
    std::os::unix::fs::symlink("style.sty", root.join("venue_kit/alias.sty")).unwrap();
    std::os::unix::fs::symlink("venue_kit", root.join("alias")).unwrap();
    assert!(read_snapshot_member(root, Path::new("venue_kit/alias.sty")).is_err());
    assert!(read_snapshot_member(root, Path::new("alias/style.sty")).is_err());
}

#[test]
fn render_refuses_a_changed_official_kit_instead_of_copying_or_falling_back() {
    let task = tempfile::tempdir().unwrap();
    let kit = task.path().join("venue_kit");
    let edition = venue::edition("neurips-2026", &venue::shipped_catalogue()).unwrap();
    let intake = json!({"edition":"neurips-2026","family":"neurips","kit_dir":kit,
        "files":edition["files"],"extracted_files":["neurips_2026.sty"]});
    let out = task.path().join("src");
    let write = || {
        write_sources(
            &out,
            &json!({}),
            &json!({"figure1_spec":null,"opening_rationale":"No overview."}),
            &Value::Null,
            (task.path(), &intake),
            &[],
            "bib",
        )
    };
    assert!(write().is_err(), "missing official kit must stop rendering");
    std::fs::create_dir(&kit).unwrap();
    std::fs::write(kit.join("neurips_2026.sty"), "modified").unwrap();
    std::fs::write(kit.join("unexpected.sty"), "unverified").unwrap();
    assert!(write().is_err(), "changed official kit must stop rendering");
    assert!(!out.join("unexpected.sty").exists());
}

fn figure_quality_presentation() -> Value {
    json!({
        "prose_chars": 18,
        "caption_dependent": false,
        "panel_width_fraction": 1.0,
        "panel_gutter_cm": 0.4,
        "panel_vertical_alignment": "center",
        "font_size_pt": 8.0,
        "palette": "editorial"
    })
}

fn passing_bar_figure() -> Value {
    json!({
        "kind": "bar",
        "categories": ["A"],
        "ylabel": "Metric",
        "series": [{"name": "run", "values": [1.0]}],
        "presentation": figure_quality_presentation()
    })
}

fn write_figure_quality_sources(root: &std::path::Path, brief: &Value, outline: &Value) -> Value {
    write_sources(
        root,
        brief,
        outline,
        &Value::Null,
        (root, &Value::Null),
        &[json!({"id":"introduction","latex":"Figure~\\ref{fig:overview} shows the result."})],
        "",
    )
    .unwrap()
}

#[test]
fn figure_quality_gate_passes_a_clean_verified_figure() {
    let task = tempfile::tempdir().unwrap();
    let brief = json!({"title":"Clean figure paper","venue_label":"ACL","palette":"editorial","sources_text":"Observed 1.0."});
    let outline = json!({
        "figure1_spec": passing_bar_figure(),
        "figure1_caption": "Measured metric on one setting."
    });
    let written = write_figure_quality_sources(task.path(), &brief, &outline);
    let audit = &written["figure_audit"];
    assert_eq!(audit["passed"], true, "{audit}");
    assert_eq!(audit["status"], "passed", "{audit}");
    assert_eq!(audit["unverified"], false, "{audit}");
    assert_eq!(audit["blocking_errors"], json!([]), "{audit}");
    assert!(figure_audit_blocking_errors(&written).is_empty());
}

#[test]
fn figure_quality_gate_blocks_bad_figures_with_depth_style_and_palette_findings() {
    let task = tempfile::tempdir().unwrap();
    let brief = json!({"title":"Bad figure paper","venue_label":"ACL","palette":"editorial","sources_text":"Observed 1.0."});
    let bad_spec = json!({
        "kind": "bar",
        "categories": ["A"],
        "ylabel": "Metric",
        "series": [{"name": "run", "values": [1.0]}],
        "presentation": {
            "prose_chars": 400,
            "caption_dependent": true,
            "panel_width_fraction": 0.05,
            "panel_gutter_cm": 0.01,
            "panel_vertical_alignment": "top",
            "font_size_pt": 5.0,
            "palette": "nature"
        }
    });
    let outline = json!({
        "figure1_spec": bad_spec,
        "figure1_caption": "A caption."
    });
    let mut second = bad_spec.clone();
    second["presentation"]["palette"] = json!("acl");
    let mut brief_with_second = brief.clone();
    brief_with_second["figures_spec"] = json!([
        {"filename": "fig_second.tex", "label": "fig:second", "section": "introduction", "caption": "Second.", "spec": second}
    ]);
    let written = write_figure_quality_sources(task.path(), &brief_with_second, &outline);
    let audit = &written["figure_audit"];
    assert_eq!(audit["passed"], false, "{audit}");
    assert_eq!(audit["status"], "failed", "{audit}");
    assert!(!figure_audit_blocking_errors(&written).is_empty());
    let blocking = audit["blocking_errors"].to_string();
    for code in [
        "large_prose_block",
        "caption_dependent_meaning",
        "narrow_panel",
        "top_aligned_panel",
        "cramped_panel",
        "font_below_house_style",
        "palette_not_house_style",
    ] {
        assert!(blocking.contains(code), "missing {code}: {blocking}");
    }
}

#[test]
fn figure_quality_gate_marks_missing_presentation_facts_unverified_and_blocks() {
    let task = tempfile::tempdir().unwrap();
    let brief = json!({"title":"Unverified figure paper","venue_label":"ACL","sources_text":"Observed 1.0."});
    let mut spec = passing_bar_figure();
    spec.as_object_mut().unwrap().remove("presentation");
    let outline = json!({"figure1_spec": spec, "figure1_caption": "A caption."});
    let written = write_figure_quality_sources(task.path(), &brief, &outline);
    let audit = &written["figure_audit"];
    assert_eq!(audit["passed"], false, "{audit}");
    assert_eq!(audit["status"], "unverified", "{audit}");
    assert_eq!(audit["unverified"], true, "{audit}");
    assert!(!figure_audit_blocking_errors(&written).is_empty());
    let blocking = audit["blocking_errors"].to_string();
    assert!(blocking.contains("figure_quality_unverified"), "{blocking}");
    assert!(blocking.contains("prose_chars"), "{blocking}");
    assert!(blocking.contains("panel_gutter_cm"), "{blocking}");
}

#[test]
fn generated_figure_receipts_bind_the_written_tex_and_reject_name_collisions() {
    let task = tempfile::tempdir().unwrap();
    let write = |brief: &Value| {
        write_sources(
            task.path(),
            brief,
            &json!({"figure1_spec":null,"opening_rationale":"Only results are plotted."}),
            &Value::Null,
            (task.path(), &Value::Null),
            &[json!({"id":"experiments","latex":"Results."})],
            "bib",
        )
    };
    let brief = json!({"results_csv": "x,y\n1,2\n3,4\n"});
    let meta = write(&brief).unwrap();
    let chart = task.path().join("figures/fig_results.tex");
    assert_eq!(meta["generated_figures"], json!(["fig_results.tex"]));
    assert_eq!(meta["results_chart"]["rows"], 2);
    assert_eq!(
        meta["results_chart"]["input_sha256"],
        sha256_bytes(brief["results_csv"].as_str().unwrap().as_bytes())
    );
    let mut record = json!({"artifacts":{"render":meta}});
    let gate = |brief: &Value, record: &Value| {
        check_deliverable(brief, record, &[], "", "")
            .0
            .into_iter()
            .any(|msg| msg.contains("results_csv"))
    };
    assert!(gate(&brief, &record), "missing figure page");
    record["artifacts"]["render"]["compile_qa"] = json!({"results_page":2});
    assert!(!gate(&brief, &record));
    assert!(gate(&json!({"results_csv":"x,y\n1,2\n3,5\n"}), &record));
    assert!(gate(&json!({}), &record));
    let mut stale = record.clone();
    stale["artifacts"]["render"]["results_chart"] = Value::Null;
    assert!(gate(&brief, &stale));
    stale["artifacts"]["render"]["results_chart"] = meta["results_chart"].clone();
    stale["artifacts"]["render"]["figure_sha256"]["fig_results.tex"] =
        json!(sha256_bytes(b"another chart"));
    assert!(gate(&brief, &stale));
    let bad = json!({"results_csv":"series,x,y\nA,10,70\nB,10,NaN\nC,10,90"});
    assert!(write(&bad).unwrap_err().contains("record 3"));
    assert_eq!(
        meta["figure_sha256"]["fig_results.tex"],
        sha256_bytes(&std::fs::read(&chart).unwrap())
    );
    let spec = json!({"kind":"bar","categories":["A"],"ylabel":"Metric","series":[{"name":"run","values":[1.0]}]});
    assert!(figures::render_figure_spec_json(&spec).is_ok());
    let mut conflicting = brief.clone();
    conflicting["figures_spec"] = json!([{"filename":"fig_results","spec":spec}]);
    assert!(write(&conflicting).is_err());
    std::fs::remove_file(&chart).unwrap();
    std::fs::create_dir(&chart).unwrap();
    assert!(
        write(&brief).is_err(),
        "failed chart writes must stop the build"
    );
}

#[test]
fn selected_draft_retains_its_own_pdf_sources_and_review_or_refuses_delivery() {
    let task = tempfile::tempdir().unwrap();
    let root = task.path().to_owned();
    let mut artifacts = json!({"draft":{"sections":[{"latex":"first"}]},"pc_review":{"decision":"first"},"blind":{"order_a_final":true}});
    let sections = artifacts["draft"]["sections"].as_array().unwrap();
    let id = revision_id(sections);
    let render = root.join("renders").join(&id);
    std::fs::create_dir_all(render.join("src")).unwrap();
    std::fs::write(render.join("src/main.tex"), "source A").unwrap();
    std::fs::write(render.join("src/refs.bib"), "bib A").unwrap();
    std::fs::write(render.join("main.pdf"), "first PDF").unwrap();
    let figures = render.join("src/figures");
    std::fs::create_dir(&figures).unwrap();
    std::fs::write(figures.join("fig.tex"), "wrong chart").unwrap();
    std::fs::write(figures.join("old.tex"), "leftover").unwrap();
    artifacts["render"] = json!({"revision":id,"pdf_sha256":sha256_bytes(b"first PDF"),"tex_sha256":sha256_bytes(b"source A"),
        "generated_figures":["fig.tex"], "figure_sha256":{"fig.tex":sha256_bytes(b"chart A")}});
    let best = reviewed_draft(&artifacts);
    artifacts["draft"]["sections"][0]["latex"] = json!("second");
    artifacts["pc_review"]["decision"] = json!("second");
    artifacts["blind"] = json!({});
    artifacts["pc_best_draft"] = best;
    let deliver = |artifacts: &Value| {
        deliver_revision(
            &root,
            artifacts,
            "bib A",
            json!({"title":"Study", "render":artifacts["render"]}),
        )
    };
    assert!(deliver(&artifacts).is_err());
    assert!(restore_reviewed_draft(&mut artifacts));
    assert_eq!(artifacts["pc_review"]["decision"], "first");
    assert_eq!(artifacts["blind"]["order_a_final"], true);
    assert!(
        deliver(&artifacts).is_err(),
        "the chart changed after compilation"
    );
    assert!(!root.join("delivered").exists());
    std::fs::write(figures.join("fig.tex"), "chart A").unwrap();
    let mut stale = artifacts.clone();
    stale["render"]["receipt"] = json!({"source_digest":sha256_bytes(b"different sources")});
    assert!(
        deliver(&stale).is_err(),
        "refuse a different compiler snapshot"
    );
    assert!(!root.join("delivered").exists());
    let mut missing = artifacts.clone();
    missing["render"]["figure_sha256"] = json!({});
    assert!(deliver(&missing).is_err());
    missing["render"]["generated_figures"] = json!(["../main.tex"]);
    missing["render"]["figure_sha256"] = json!({"../main.tex":sha256_bytes(b"source A")});
    assert!(deliver(&missing).is_err());
    assert!(!root.join("delivered").exists());
    let delivered = root.join("delivered");
    std::fs::write(&delivered, "occupied").unwrap();
    assert!(deliver(&artifacts).is_err());
    assert_eq!(std::fs::read(&delivered).unwrap(), b"occupied");
    assert_eq!(
        std::fs::read_dir(&root).unwrap().count(),
        2,
        "failed staging must clean up"
    );
    std::fs::remove_file(&delivered).unwrap();
    deliver(&artifacts).unwrap();
    let manifest: Value =
        serde_json::from_slice(&std::fs::read(delivered.join("manifest.json")).unwrap()).unwrap();
    let inventory = manifest["artifacts"].as_array().unwrap();
    assert!(inventory.contains(&json!("figures/fig.tex")));
    assert!(inventory
        .iter()
        .all(|file| delivered.join(file.as_str().unwrap()).is_file()));
    assert_eq!(
        std::fs::read(root.join("delivered/figures/fig.tex")).unwrap(),
        b"chart A"
    );
    assert!(!root.join("delivered/figures/old.tex").exists());
    deliver(&artifacts).unwrap();
    std::fs::write(root.join("delivered/figures/fig.tex"), "user edit").unwrap();
    assert!(deliver(&artifacts).is_err());
    assert_eq!(
        std::fs::read(root.join("delivered/figures/fig.tex")).unwrap(),
        b"user edit"
    );
    assert_eq!(
        std::fs::read(root.join("delivered/main.pdf")).unwrap(),
        b"first PDF"
    );
    std::fs::write(root.join("delivered/figures/fig.tex"), "chart A").unwrap();
    std::fs::write(render.join("main.pdf"), "other PDF").unwrap();
    assert!(deliver(&artifacts).is_err());
}
use super::*;

fn grounded_novelty() -> Value {
    let neighbors = [json!({"title":"Prior study","summary":"Change was −8.6% on held-out data."})];
    let mut audit = gates::ground_positions(
        &neighbors,
        "",
        &json!({"closest":0, "positions":[{
            "neighbor":0, "quote":"−8.6% on held-out data.", "they_do":"pool first",
            "we_add":"merge by key", "shared_assumption":"finite memory", "delta_clear":true
        }]}),
    );
    audit["neighbors"] = json!(neighbors);
    audit
}

#[test]
fn novelty_repair_cannot_hide_an_unresolved_comparison() {
    let neighbors = [
        json!({"title":"Cache","summary":"Uses recency."}),
        json!({"title":"Pool","summary":"No gain with the same memory."}),
    ];
    let objection =
        json!({"neighbor":1,"quote":"No gain with the same memory.","delta_clear":false});
    let original = json!({"closest":0,"positions":[{"neighbor":0,"delta_clear":true},objection]});
    let fix = json!({"neighbor":0,"quote":"Uses recency.","they_do":"evict","we_add":"merge",
        "shared_assumption":"finite memory","delta_clear":true});
    let mut revision = json!({"closest":1,"positions":[fix]});
    for replace in [false, true] {
        if replace {
            revision["positions"].as_array_mut().unwrap().push(json!({
                "neighbor":1,"quote":"No gain with the same memory.","they_do":"pool",
                "we_add":"merge","shared_assumption":"finite memory","delta_clear":true
            }));
        }
        let audit = repaired_positions(&neighbors, "", &original, revision.clone());
        assert_eq!(audit["errors"], json!([]));
        assert_eq!(audit["closest"], 0);
        assert_eq!(audit["positions"][1]["delta_clear"], false);
        assert_eq!(audit["positions"][1]["quote"], objection["quote"]);
    }
}

#[test]
fn delivery_binds_every_proposed_title_field_to_linked_results() {
    let source = "Accuracy changed by −8.36%. Unselected run reported +42.0%.";
    let brief = json!({"sources_text":source,"verify_citations_online":false});
    let facts = json!([{"id":"e","source":"results","text":"Accuracy changed by −8.36%."}]);
    let claims =
        json!([{"claim":"Accuracy changed by −8.36%.","fact_ids":["e"],"strength":"strong"}]);
    let mut record = json!({"artifacts":{
        "dossier":{"facts":facts},"evidence":gates::ground_claims(&facts,&claims),
        "novelty":grounded_novelty(),"outline":{"opening_rationale":"Text first."}
    }});
    let errors = |record: &Value| check_deliverable(&brief, record, &[], "", source).0;
    assert!(
        errors(&record).is_empty(),
        "older job without title options"
    );
    record["artifacts"]["outline"]["title_options"] = json!([]);
    assert!(errors(&record).is_empty(), "older job with an empty list");
    let option = json!({"title":"Accuracy changes by −8.36%","support":"Observed −8.36%",
        "boundary":"Only the held-out set","difference":"Tested after pooling"});
    record["artifacts"]["outline"]["title_options"] = json!([option]);
    assert!(errors(&record).is_empty(), "{:?}", errors(&record));
    for field in ["title", "support", "boundary", "difference"] {
        for bad in [
            " ",
            "Accuracy gain +42.0%",
            "Accuracy gain +8.36%",
            "Accuracy changed by −8.36",
        ] {
            let mut altered = record.clone();
            altered["artifacts"]["outline"]["title_options"][0][field] = json!(bad);
            assert!(
                errors(&altered)
                    .iter()
                    .any(|err| err.contains(&format!("title_options[0].{field}"))),
                "{field}: {bad}"
            );
        }
    }
}

#[test]
fn delivery_checks_the_opening_against_linked_results_even_after_resume() {
    let source = "Held-out accuracy was 72.16%. Unselected run 93.47%.";
    let brief = json!({"sources_text":source, "verify_citations_online":false});
    let facts = json!([{"id":"e","source":"results","text":"Held-out accuracy was 72.16%."}]);
    let claims =
        json!([{"claim":"Held-out accuracy was 72.16%.","fact_ids":["e"],"strength":"strong"}]);
    let record = json!({"artifacts":{
        "dossier":{"facts":facts}, "evidence":gates::ground_claims(&facts,&claims),
        "novelty":grounded_novelty(), "render":{"compile_qa":{"overview_page":1}},
        "outline":{"figure1_caption":"Held-out accuracy.", "figure1_spec":{
            "kind":"bar","categories":["Selected"],"ylabel":"Accuracy (%)",
            "series":[{"name":"Model","values":[72.16]}]
        }}
    }});
    let intro = [
        json!({"id":"introduction","latex":r"Figure~\ref{fig:overview} shows the measured accuracy."}),
    ];
    let errors = |record: &Value| check_deliverable(&brief, record, &intro, "", source).0;
    assert!(errors(&record).is_empty(), "{:?}", errors(&record));
    for (key, value) in [
        (
            "/artifacts/outline/figure1_caption",
            json!("Accuracy reached 93.47%."),
        ),
        (
            "/artifacts/outline/figure1_spec/series/0/values/0",
            json!(93.47),
        ),
    ] {
        let mut other = record.clone();
        *other.pointer_mut(key).unwrap() = value;
        assert!(errors(&other).iter().any(|e| e.contains("93.47")), "{key}");
    }
}

#[test]
fn delivery_scopes_empirical_numbers_to_their_section_even_after_resume() {
    let brief = json!({"sources_text":"Accuracy fell to 72.16%. Unselected run 93.47%.",
        "survey_md":"Prior work achieved 86.29%.", "verify_citations_online":false});
    let facts = json!([{"id":"e","source":"results","text":"Accuracy fell to 72.16%."},
        {"id":"s","source":"survey","text":"Prior work achieved 86.29%."}]);
    let claims = json!([{"claim":"Accuracy fell to 72.16%.","fact_ids":["e"],"strength":"strong"}]);
    let record = json!({"artifacts":{"dossier":{"facts":facts},"evidence":gates::ground_claims(&facts,&claims),"novelty":grounded_novelty()}});
    let errors = |id: &str, latex: &str| {
        check_deliverable(
            &brief,
            &record,
            &[json!({"id":id,"latex":latex})],
            "",
            brief["sources_text"].as_str().unwrap(),
        )
        .0
    };
    assert!(errors("related_work", r"Prior work achieved 86.29\%.").is_empty());
    assert!(errors("experiments", r"Other run 93.47\%.").is_empty());
    assert!(errors("abstract", r"Accuracy fell to 72.16\%.").is_empty());
    assert!(
        errors("related_work", r"Earlier work \citep[see][p. 2]{missing}.")
            .iter()
            .any(|error| error.contains("citation missing"))
    );
    for (section, value) in [
        ("experiments", "86.29"),
        ("abstract", "93.47"),
        ("conclusion", "86.29"),
    ] {
        let rejected = errors(section, &format!("We obtain {value}\\%."));
        assert!(
            rejected
                .iter()
                .any(|e| e.contains(section) && e.contains(value)),
            "{section} {rejected:?}"
        );
    }
}

#[test]
fn provider_region_failure_is_actionable_without_copying_provider_text() {
    let refusal = ProviderOutcome::HttpError {
        status: 403,
        detail: r#"{"error":{"type":"RegionError","message":"private"}} "#.to_owned(),
        partial_text: "private".to_owned(),
    };
    assert_eq!(
        document_provider_error(&refusal),
        "research_document_provider_region_unavailable"
    );
    assert_eq!(
        document_provider_error(&ProviderOutcome::HttpError {
            status: 403,
            detail: r#"{"error":{"message":"{\"error\":{\"type\":\"RegionError\"}}"}}"#.into(),
            partial_text: String::new(),
        }),
        "research_document_provider_region_unavailable"
    );
    assert_eq!(
        document_provider_error(&ProviderOutcome::HttpError {
            status: 403,
            detail: "private".into(),
            partial_text: String::new()
        }),
        "research_document_provider_failed"
    );
}

#[test]
fn opening_figure_is_explained_early_or_explicitly_omitted() {
    let mut outline = json!({"figure1_spec":{"kind":"paradigm_contrast",
        "prior_title":"Eviction","prior_steps":["Full cache","Drop key"],
        "failure_callout":"Rare keys disappear",
        "ours_title":"Aggregation","ours_steps":["Equal keys","Pool values"],
        "invariant_callout":"Preserve mass"},
        "figure1_caption":"Pooling keeps the aggregate contribution of identical keys."});
    let brief =
        json!({"title":"A worked example","venue_label":"ACL","sources_text":"A synthetic cache."});
    let intro = json!({"id":"introduction","title":"Introduction","latex":r"An opening sentence. Figure~\ref{fig:overview} follows the same key."});
    let root =
        std::env::temp_dir().join(format!("opening-{}-{}", std::process::id(), now_unix_ms()));
    write_sources(
        &root,
        &brief,
        &outline,
        &Value::Null,
        (&root, &Value::Null),
        &[intro],
        "",
    )
    .unwrap();
    let tex = std::fs::read_to_string(root.join("main.tex")).unwrap();
    assert!(tex.find(r"\begin{figure}[t]").unwrap() < tex.find("An opening sentence").unwrap());
    assert!(root.join("figures/fig_overview.tex").exists());
    assert!(opening_figure(&outline, &brief).unwrap().is_some());
    assert!(!explains_overview("% see \\ref{fig:overview}"));
    assert!(explains_overview(
        r"Figure~\ref{fig:overview} shows the difference."
    ));
    outline["figure1_caption"] = json!("Pooling improves accuracy by 83.9%.");
    assert!(opening_figure(&outline, &brief).is_err());
    outline["figure1_caption"] = json!("A caption.");
    outline["figure1_spec"]["prior_steps"] = json!([]);
    assert!(opening_figure(&outline, &brief).is_err());
    assert!(opening_figure(&json!({}), &brief).is_err());
    assert!(opening_figure(
        &json!({"figure1_spec":null,"opening_rationale":"The contribution is a proof."}),
        &brief
    )
    .unwrap()
    .is_none());
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
#[ignore = "requires a local pdflatex installation and the paper TeX packages"]
fn opening_figure_survives_the_resident_build_and_reports_its_page() {
    let root = std::env::temp_dir().join(format!(
        "opening-build-{}-{}",
        std::process::id(),
        now_unix_ms()
    ));
    let plan = json!({"figure1_spec":{"kind":"paradigm_contrast",
        "prior_title":"Discard","prior_steps":["Repeated key","Drop a copy"],
        "failure_callout":"Mass decreases",
        "ours_title":"Count","ours_steps":["Repeated key","Keep multiplicity"],
        "invariant_callout":"Mass is preserved"},
        "figure1_caption":"A count restores the mass of equal logits."});
    let written = write_sources(
        &root,
        &json!({"title":"When keys repeat","venue_label":"ACL","results_csv":"series,calls,accuracy (%)\nBaseline,10,70\nVariant,10,86"}),
        &plan,
        &Value::Null,
        (&root,&Value::Null),
        &[json!({"id":"abstract","latex":"We compare two treatments of repeated keys."}),
          json!({"id":"introduction","title":"Introduction","latex":r"Figure~\ref{fig:overview} shows how dropping one copy changes the mass."}),
          json!({"id":"experiments","title":"Experiments","latex":r"Figure~\ref{fig:results} compares the same budget."})],
        "@article{example,author={A. Researcher},title={An example},year={2024}}",
    ).unwrap();
    let result = tofu_paper::build_runner::build_project_explicit(
        &root,
        "main.tex",
        7,
        &"a".repeat(64),
        &"b".repeat(32),
        "pdflatex",
        &|| false,
    )
    .unwrap();
    std::fs::remove_dir_all(root).unwrap();
    assert_eq!(result.receipt["status"], "success", "{}", result.receipt);
    assert_eq!(result.receipt["source_digest"], written["source_digest"]);
    let log = read_artifact_text(&result.artifacts, ".log").unwrap();
    let qa = gates::parse_compile_logs(&log, Some(&result.aux_labels), None);
    assert_eq!(qa["overview_page"], 1, "{qa}");
    assert!(qa["results_page"].as_u64().is_some(), "{qa}");
    assert_eq!(qa["body_pages"], 1, "{qa}");
    assert_eq!(qa["overfull_count"], 0, "{qa}");
}

#[test]
fn resumed_evidence_is_bound_to_results_and_excludes_bibliography_metadata() {
    let brief = json!({"sources_text":"Accuracy fell to 72%.","survey_md":"Prior work.","references_bib":"pages=777"});
    let facts = json!([{"id":"e","source":"results","text":"Accuracy fell to 72%."}]);
    let claims = json!([{"claim":"Accuracy fell to 72%.","fact_ids":["e"],"strength":"strong"}]);
    let mut record = json!({"artifacts":{"dossier":{"facts":facts},"evidence":gates::ground_claims(&facts,&claims),"novelty":grounded_novelty()}});
    assert!(source_errors(&brief, &record).is_empty());
    for (key, invalid) in [
        ("title", json!("Another paper")),
        ("quote", json!("8.6% on held-out data.")),
        ("delta_clear", json!(false)),
    ] {
        let mut damaged = record.clone();
        damaged["artifacts"]["novelty"]["positions"][0][key] = invalid;
        assert!(!source_errors(&brief, &damaged).is_empty(), "{key}");
    }
    let mut missing = record.clone();
    missing["artifacts"]["novelty"] = Value::Null;
    assert!(!source_errors(&brief, &missing).is_empty());
    for (key, invalid) in [
        ("errors", json!(["unresolved link"])),
        ("experiment_requests", json!([{"claim":"No falsifier"}])),
        ("experiment_requests", Value::Null),
    ] {
        let mut damaged = record.clone();
        damaged["artifacts"]["evidence"][key] = invalid;
        assert!(!source_errors(&brief, &damaged).is_empty(), "{key}");
    }
    let mut swapped = record.clone();
    swapped["artifacts"]["evidence"]["claims"][0]["evidence"] = json!("Accuracy rose to 72%.");
    assert!(!source_errors(&brief, &swapped).is_empty());
    record["artifacts"]["dossier"]["facts"][0] =
        json!({"id":"e","source":"survey","text":"pages=777"});
    assert!(!gates::dossier_errors(
        &record["artifacts"]["dossier"]["facts"],
        &dossier_sources(&brief)
    )
    .is_empty());
}

#[test]
fn resilient_json_parser_recovers_fences_prose_trailing_commas_and_latex_backslashes() {
    let raw = "Sure! Here is the JSON:\n```json\n{\n  \"caption\": \"Preserves $\\mathbf{K}_e^\\top \\mathbf{V}_e$ with \\textbf{2.9\\times} gain and \\frac{1}{2} \\ref{eq:1},\",\n  \"items\": [\"\\begin{equation}\", \"\\mathcal{O}(d)\",],\n}\n```\nHope that helps!";
    let parsed = parse_json_resilient(raw).expect("must recover JSON with raw LaTeX");
    let cap = parsed["caption"].as_str().unwrap();
    assert!(cap.contains("\\mathbf{K}_e^\\top"), "{cap}");
    assert!(cap.contains("\\textbf{"), "{cap}");
    assert!(cap.contains("\\frac{1}{2}"), "{cap}");
    assert!(cap.contains("\\ref{eq:1}"), "{cap}");
    assert_eq!(parsed["items"][0], "\\begin{equation}");
}

#[test]
fn scientist_order_drafts_method_and_experiments_before_intro_and_abstract_last() {
    let secs = vec![
        json!({"id": "abstract"}),
        json!({"id": "introduction"}),
        json!({"id": "related_work"}),
        json!({"id": "method"}),
        json!({"id": "experiments"}),
        json!({"id": "limitations"}),
        json!({"id": "conclusion"}),
    ];
    let order: Vec<&str> = scientist_draft_order(&secs)
        .into_iter()
        .map(|i| secs[i]["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        order,
        vec![
            "method",
            "experiments",
            "introduction",
            "related_work",
            "limitations",
            "conclusion",
            "abstract"
        ]
    );
}

#[test]
fn blind_pair_prompt_remains_strictly_style_blind() {
    let p = BLIND_PAIR_SYSTEM_PROMPT.to_lowercase();
    for forbidden in [
        "checklist",
        "lint",
        "ai-slop",
        "cliché",
        "furthermore",
        "throat-clearing",
        "hedge",
        "rubric",
    ] {
        assert!(
            !p.contains(forbidden),
            "blind_pair prompt must remain strictly style-blind (found {forbidden:?})"
        );
    }
}

#[cfg(unix)]
#[test]
fn standalone_figure_compiles_sandboxes_tex_and_fails_closed_when_missing() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let record = dir.path().join("invoked.txt");
    let fake = dir.path().join("fake-pdflatex");
    std::fs::write(
        &fake,
        format!(
            "#!/bin/sh\nprintf 'ARGS:%s\\n' \"$*\" > \"{}\"\nprintf 'ENV:openin=%s openout=%s shell=%s\\n' \"$openin_any\" \"$openout_any\" \"$shell_escape\" >> \"{}\"\nprintf 'CWD:%s\\n' \"$PWD\" >> \"{}\"\nprintf 'OUT:%s\\n' \"$TEXMFOUTPUT\" >> \"{}\"\n",
            record.display(),
            record.display(),
            record.display(),
            record.display(),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();

    assert!(standalone_figure_compiles_with(
        fake.to_str().unwrap(),
        "\\begin{tikzpicture}\\end{tikzpicture}",
        PalettePreset::from_name(None),
        std::time::Duration::from_secs(5),
    ));
    let logged = std::fs::read_to_string(&record).unwrap();
    assert!(logged.contains("-no-shell-escape"), "{logged}");
    assert!(logged.contains("-- ./fig.tex"), "{logged}");
    assert!(
        logged.contains("ENV:openin=p openout=p shell=f"),
        "{logged}"
    );
    let cwd_line = logged
        .lines()
        .find_map(|l| l.strip_prefix("CWD:"))
        .expect("missing CWD line");
    let out_line = logged
        .lines()
        .find_map(|l| l.strip_prefix("OUT:"))
        .expect("missing OUT line");
    assert_eq!(cwd_line, out_line);
    assert!(
        Path::new(cwd_line)
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("tofu-fig-check-")),
        "expected random tempdir prefix: {cwd_line}"
    );
    assert!(
        !Path::new(cwd_line).exists(),
        "standalone temp dir must be cleaned up on drop"
    );

    let missing = dir.path().join("definitely-missing-pdflatex");
    assert!(
        !standalone_figure_compiles_with(
            missing.to_str().unwrap(),
            "\\begin{tikzpicture}\\end{tikzpicture}",
            PalettePreset::from_name(None),
            std::time::Duration::from_secs(5),
        ),
        "missing pdflatex binary must fail closed"
    );

    let slow = dir.path().join("slow-pdflatex");
    std::fs::write(&slow, "#!/bin/sh\nsleep 1\n").unwrap();
    std::fs::set_permissions(&slow, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(
        !standalone_figure_compiles_with(
            slow.to_str().unwrap(),
            "\\begin{tikzpicture}\\end{tikzpicture}",
            PalettePreset::from_name(None),
            std::time::Duration::from_millis(50),
        ),
        "hung pdflatex binary must fail closed on timeout"
    );
}

#[test]
fn graphic_geometry_unverified_marks_visual_audit_blocking_and_not_green() {
    let mut visual = json!({
        "passed": true,
        "blocking_errors": [],
        "total_text_overlaps": 0
    });
    mark_graphic_geometry_unverified(
        &mut visual,
        "mutool draw -F svg failed to execute: No such file",
    );
    assert_eq!(visual["passed"], false);
    assert_eq!(visual["unverified"], true);
    assert_eq!(visual["graphics_unverified"], true);
    let errs = visual["blocking_errors"].as_array().unwrap();
    assert!(errs.iter().any(|v| v
        .as_str()
        .unwrap()
        .contains("[pdf_graphic_geometry_unverified]")));
    assert!(errs.iter().any(|v| v
        .as_str()
        .unwrap()
        .contains("mutool draw -F svg failed to execute")));
    let g = &visual["graphic_geometry_audit"];
    assert_eq!(g["passed"], false);
    assert_eq!(g["unverified"], true);
    assert!(
        g["blocking_errors"][0]
            .as_str()
            .unwrap()
            .starts_with("[pdf_graphic_geometry_unverified]"),
        "{g}"
    );
}

#[test]
fn graphic_overlap_audit_merge_propagates_blocking_errors_and_fails_gate() {
    let mut visual = json!({
        "passed": true,
        "blocking_errors": [],
        "total_text_overlaps": 0
    });
    let xml = r#"<doc><page width="200" height="100">
  <line><word xMin="20" yMin="30" xMax="60" yMax="40">Hello</word></line>
</page></doc>"#;
    let svg = r##"<svg width="200pt" height="100pt"><defs><path id="font_1_1" d="M0 0 H0.8 V1 H0 Z"/></defs><use data-text="Hello" xlink:href="#font_1_1" transform="matrix(30 0 0 -10 20 40)"/><image x="10" y="20" width="80" height="30" /></svg>"##;
    let pages = document_engine::parse_mutool_svg_graphics(svg).expect("svg");
    let graphic_audit = document_engine::audit_pdf_graphic_overlaps(xml, &pages);
    merge_graphic_audit_into_visual_geometry(&mut visual, graphic_audit);
    assert_eq!(visual["passed"], false, "{visual}");
    let errs = visual["blocking_errors"].as_array().unwrap();
    assert!(
        errs.iter()
            .any(|v| v.as_str().unwrap().starts_with("[graphic_text_overlaps]")),
        "{errs:?}"
    );
    assert_eq!(visual["graphic_geometry_audit"]["passed"], false);
}

#[test]
fn graphic_unverified_audit_merge_propagates_unverified_to_visual_geometry() {
    let mut visual = json!({
        "passed": true,
        "unverified": false,
        "blocking_errors": [],
        "total_text_overlaps": 0
    });
    let xml = r#"<doc><page width="100" height="100">
  <line><word xMin="10" yMin="10" xMax="30" yMax="30">Q</word></line>
</page></doc>"#;
    let svg =
        r#"<svg width="100pt" height="100pt"><circle cx="10" cy="10" r="5" fill="black"/></svg>"#;
    let pages = document_engine::parse_mutool_svg_graphics(svg).expect("bad page retained");
    let graphic_audit = document_engine::audit_pdf_graphic_overlaps(xml, &pages);
    assert_eq!(graphic_audit["unverified"], true, "{graphic_audit}");
    merge_graphic_audit_into_visual_geometry(&mut visual, graphic_audit);
    assert_eq!(visual["passed"], false, "{visual}");
    assert_eq!(visual["unverified"], true, "{visual}");
    let errs = visual["blocking_errors"].as_array().unwrap();
    assert!(
        errs.iter().any(|v| v
            .as_str()
            .unwrap()
            .starts_with("[pdf_graphic_geometry_unverified]")),
        "{errs:?}"
    );
}

#[test]
fn planned_restart_defers_resumable_document_job_without_writing_stage_failed() {
    use crate::engine::serve::bootstrap_turn::mock_storage_tests::{MockReply, MockStorage};
    use std::sync::{Arc, Mutex};

    let saw_defer = Arc::new(Mutex::new(false));
    let saw_defer_w = Arc::clone(&saw_defer);
    let mock = MockStorage::start("research-doc-planned-restart", move |req, _| {
        match req.operation.as_str() {
            "worker_job.claim_state" => MockReply::Ok(json!({"ok": true})),
            "worker_job.defer" => {
                *saw_defer_w.lock().unwrap() = true;
                MockReply::Ok(json!({"ok": true}))
            }
            "record.put" => {
                panic!(
                    "planned restart must NEVER write stage_failed (got {})",
                    req.payload
                )
            }
            "worker_job.complete" => {
                panic!(
                    "planned restart must NEVER mark research_document job failed (got {})",
                    req.payload
                )
            }
            other => panic!("unexpected op during research_document planned restart: {other}"),
        }
    });
    mock.ctx().shutdown.store(true, Ordering::SeqCst);
    let job_id = doc_contract::job_id(7, "doc-task-1");
    let job = json!({
        "taskId": job_id,
        "userId": 7,
        "replayCursor": 0,
        "cancelSequence": 0,
        "wakeSequence": 0,
        "payload": {"researchTaskId": "doc-task-1"},
    });
    let claim = WorkerClaim {
        worker_id: "w-doc".into(),
        fencing_token: 2,
    };
    execute(mock.ctx(), &job, &job_id, &claim);
    assert!(
        *saw_defer.lock().unwrap(),
        "planned restart must defer research_document job cleanly"
    );
    assert_eq!(
        document_provider_error(&ProviderOutcome::Cancelled {
            partial_text: String::new()
        }),
        "research_document_interrupted"
    );
}

#[test]
fn save_stage_revalidates_claim_and_rollback_clears_stale_critique_and_best_draft() {
    use crate::engine::serve::bootstrap_turn::mock_storage_tests::{MockReply, MockStorage};

    // 1. Stale claim MUST fail before writing `record.put`.
    let mock = MockStorage::start("research-doc-fenced-save", move |req, _| {
        match req.operation.as_str() {
            "worker_job.claim_state" => MockReply::Ok(json!({"ok": false})),
            "record.put" => panic!("save_stage must NOT write when worker claim is lost"),
            other => panic!("unexpected op: {other}"),
        }
    });
    let cancel = CancelToken::new();
    let claim = WorkerClaim {
        worker_id: "w-stale".into(),
        fencing_token: 1,
    };
    let err = save_stage(
        mock.ctx(),
        7,
        "7:doc-task-2",
        1,
        &json!({"stage": "draft"}),
        &doc_contract::job_id(7, "doc-task-2"),
        &claim,
        &cancel,
    )
    .unwrap_err();
    assert_eq!(err, DocumentRunError::LostClaim);

    // 2. Rollback to visuals/novelty clears stale `critique` and `best_draft`.
    let mut record = json!({
        "artifacts": {
            "critique": {"findings": []},
            "best_draft": {"sections": [{"id": "old"}]},
            "render": {"pdf": "old.pdf"},
            "blind": {"winner": "A"},
            "pc_best_draft": {"sections": [{"id": "old"}]},
            "draft": {"sections": [{"id": "cur"}]},
        }
    });
    clear_stale_rollback_artifacts(&mut record, false);
    assert!(record["artifacts"].get("critique").is_none());
    assert!(record["artifacts"].get("best_draft").is_none());
    assert!(record["artifacts"].get("pc_best_draft").is_some());

    record["artifacts"]["critique"] = json!({"findings": []});
    record["artifacts"]["best_draft"] = json!({"sections": []});
    clear_stale_rollback_artifacts(&mut record, true);
    assert!(record["artifacts"].get("critique").is_none());
    assert!(record["artifacts"].get("best_draft").is_none());
    assert!(record["artifacts"].get("render").is_none());
    assert!(record["artifacts"].get("blind").is_none());
    assert!(record["artifacts"].get("pc_best_draft").is_none());
}
