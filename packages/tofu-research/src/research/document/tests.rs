use super::*;

#[test]
fn new_outline_requires_title_suggestions_with_reasons_and_limits() {
    let sections = REQUIRED_SECTIONS.map(|id| json!({"id":id,"takeaway":id}));
    let valid = json!({"title":"When pooling fails","support":"Held-out accuracy fell",
            "boundary":"Only repeated keys","difference":"Tests the bounded case"});
    let mut plan = json!({"sections":sections,"opening_rationale":"Lead with the definition.","title_options":[valid]});
    assert!(outline_errors(&plan).is_empty());
    for options in [
        Value::Null,
        json!([]),
        json!("draft title"),
        json!([{"title":"Pool"}]),
    ] {
        plan["title_options"] = options;
        assert!(outline_errors(&plan)
            .iter()
            .any(|err| err.contains("title_options")));
    }
}

#[test]
fn linked_opening_rejects_reversed_signs_in_values_and_captions() {
    let claims = json!([{"evidence":"The measured change was −8.36%."}]);
    let mut plan = json!({"figure1_spec":{"kind":"bar","categories":["Change"],
            "series":[{"name":"Model","values":[-8.36]}],"ylabel":"Change (%)"},
            "figure1_caption":"Change was −8.36%."});
    assert_eq!(linked_opening_errors(&plan, &claims), Vec::<String>::new());
    plan["figure1_spec"]["series"][0]["values"][0] = json!(8.36);
    assert!(!linked_opening_errors(&plan, &claims).is_empty());
    plan["figure1_spec"]["series"][0]["values"][0] = json!(-8.36);
    plan["figure1_caption"] = json!("Change was +8.36%.");
    assert!(!linked_opening_errors(&plan, &claims).is_empty());
}

#[test]
fn opening_visual_checks_adjacent_array_measurements_individually() {
    let mut plan = json!({"figure1_spec":{"kind":"bar","categories":["A","B"],
            "series":[{"name":"Model","values":[71.5,83.9]}],"ylabel":"Accuracy (%)",
            "title":"Performance (%)"},"figure1_caption":"Paired measurements."});
    let brief = json!({"sources_text":"A scored 71.5% and B scored 83.9%."});
    assert!(opening_figure(&plan, &brief).unwrap().unwrap().wide);
    plan["figure1_caption"] = json!("Figure 1. Paired measurements.");
    assert_eq!(
        opening_figure(&plan, &brief).unwrap().unwrap().caption,
        "Paired measurements."
    );
    plan["figure1_caption"] = json!("Figure 1: Gains of 98.2%.");
    assert!(opening_figure(&plan, &brief)
        .err()
        .unwrap()
        .contains("98.2"));
    plan["figure1_caption"] = json!("Paired measurements.");
    plan["figure1_spec"]["series"][0]["values"][1] = json!(92.7);
    assert!(opening_figure(&plan, &brief)
        .err()
        .unwrap()
        .contains("92.7"));
}

fn concrete_hero_plan() -> Value {
    json!({
        "figure1_spec": {
            "kind": "concept_hero",
            "concrete_example": "A café remaking a spilled oat latte",
            "stages": [
                {"short_label": "Order slip", "role": "input"},
                {"short_label": "Steam milk", "role": "process"},
                {"short_label": "Pour espresso", "role": "process"},
                {"short_label": "Oat latte", "role": "output"}
            ]
        },
        "figure1_caption": "The same order slip rebuilds the oat latte step by step."
    })
}

#[test]
fn opening_concept_hero_requires_a_concrete_example_and_short_role_labels() {
    let brief = json!({"sources_text": ""});
    let mut plan = concrete_hero_plan();
    let figure = opening_figure(&plan, &brief).unwrap().unwrap();
    assert!(!figure.wide);
    for expected in [
        "A café remaking a spilled oat latte",
        "Order slip",
        "Steam milk",
        "Pour espresso",
        "Oat latte",
    ] {
        assert!(
            figure.tex.contains(expected),
            "missing {expected}: {}",
            figure.tex
        );
    }
    assert!(figure.tex.contains("(n0.south) -- (n1.north)"));
    assert!(linked_opening_errors(&plan, &json!([])).is_empty());

    // Missing concrete example is rejected at the shared outline gate.
    plan["figure1_spec"]["concrete_example"] = json!("");
    let errs = linked_opening_errors(&plan, &json!([]));
    assert!(
        errs.iter().any(|e| e.contains("concrete_example")),
        "{errs:?}"
    );
    plan["figure1_spec"]["concrete_example"] = json!("A café remaking a spilled oat latte");

    // Metric-number piles are rejected even when the numbers appear in sources.
    plan["figure1_spec"]["stages"][1]["short_label"] = json!("87.3% / 91.1% / 72.0%");
    let grounded = json!([{"evidence": "Scores were 87.3% / 91.1% / 72.0%."}]);
    let errs = linked_opening_errors(&plan, &grounded);
    assert!(
        errs.iter().any(|e| e.contains("contains a number")),
        "{errs:?}"
    );
    plan["figure1_spec"]["stages"][1]["short_label"] = json!("Steam milk");

    // Bullet/long-list blobs are rejected instead of overflowing a node.
    plan["figure1_spec"]["stages"][2]["short_label"] = json!("- Steam milk\n- Pour espresso");
    let err = opening_figure(&plan, &brief).err().unwrap();
    assert!(
        err.contains("multi-line") || err.contains("bullet/list"),
        "{err}"
    );
    plan["figure1_spec"]["stages"][2]["short_label"] = json!("Pour espresso");

    // Roles must follow input -> process* -> output and stage count is 3-6.
    plan["figure1_spec"]["stages"][1]["role"] = json!("output");
    let err = opening_figure(&plan, &brief).err().unwrap();
    assert!(err.contains("role"), "{err}");
    plan["figure1_spec"]["stages"][1]["role"] = json!("process");
    plan["figure1_spec"]["stages"][1]
        .as_object_mut()
        .unwrap()
        .remove("role");
    let err = opening_figure(&plan, &brief).err().unwrap();
    assert!(err.contains("role"), "{err}");
    plan["figure1_spec"]["stages"][1]["role"] = json!("process");
    plan["figure1_spec"]["stages"]
        .as_array_mut()
        .unwrap()
        .truncate(2);
    let err = opening_figure(&plan, &brief).err().unwrap();
    assert!(err.contains("semantic stages"), "{err}");
}

#[test]
fn novelty_quotes_bind_number_and_work_boundaries_at_the_same_source_occurrence() {
    let neighbors = [json!({"title":"Pool", "bib_key":"pool24",
            "summary":"The change was −9.5% on held-out cases. Other trials reached 9.5%."})];
    let audit = |survey: &str, quote: &str| {
        ground_positions(
            &neighbors,
            survey,
            &json!({
                "closest":0, "positions":[{"neighbor":0, "quote":quote, "they_do":"pool first",
                    "we_add":"merge on demand","shared_assumption":"bounded storage","delta_clear":true}]
            }),
        )
    };
    for (survey, quote) in [
        ("", "9.5% on held-out cases"),
        ("pool24 lost 8.2% under load.", "pool24 lost 8.2"),
        (
            "xpool24 lost under load. pool24 used a different setup.",
            "pool24 lost under load.",
        ),
        ("No change for pool24b.", "No change for pool24"),
    ] {
        assert_ne!(audit(survey, quote)["errors"], json!([]), "{quote}");
    }
    assert_eq!(audit("", "−9.5% on held-out cases")["errors"], json!([]));
    let survey = "xpool24 lost under load. Later, pool24 lost under load.";
    assert_eq!(
        audit(survey, "pool24 lost under load.")["errors"],
        json!([])
    );
}

#[test]
fn novelty_requires_a_grounded_difference_from_the_actual_closest_neighbor() {
    let neighbors = vec![
        json!({"title":"Cache","summary":"Evict by recency."}),
        json!({"title":"Pool","bib_key":"pool24"}),
    ];
    let survey = "pool24 pools tokens before retrieval.";
    let mut reply = json!({"closest":0, "positions":[
        {"neighbor":0,"quote":"Evict by recency.","they_do":"recency eviction","we_add":"merge by key","shared_assumption":"finite cache","delta_clear":true},
        {"neighbor":1,"quote":survey,"they_do":"pool first","we_add":"merge on demand","shared_assumption":"bounded storage","delta_clear":true}
    ]});
    let audit = ground_positions(&neighbors, survey, &reply);
    assert_eq!(audit["errors"], json!([]));
    assert_eq!(audit["positions"][0]["title"], "Cache");
    assert_eq!(audit["positions"][1]["source"], "survey");
    for bad in [
        json!({"delta_clear":true}),
        json!({"closest":1,"positions":[]}),
    ] {
        assert_ne!(
            ground_positions(&neighbors, survey, &bad)["errors"],
            json!([])
        );
    }
    for (key, value) in [
        ("neighbor", json!(1)),
        ("quote", json!(survey)),
        ("delta_clear", json!(false)),
        ("we_add", json!("")),
    ] {
        let mut bad = reply.clone();
        bad["positions"][0][key] = value;
        assert_ne!(
            ground_positions(&neighbors, survey, &bad)["errors"],
            json!([]),
            "{key}"
        );
    }
    reply["positions"][1]["quote"] = json!("pool24");
    assert_ne!(
        ground_positions(&neighbors, survey, &reply)["errors"],
        json!([])
    );
    reply["positions"][1]["quote"] = json!("pools tokens");
    assert_ne!(
        ground_positions(&neighbors, survey, &reply)["errors"],
        json!([])
    );
}

#[test]
fn evidence_uses_only_linked_results_and_routes_gaps_to_experiments() {
    let facts = json!([
        {"id":"main","source":"results","text":"Held-out accuracy fell from 86.71 to 81.32."},
        {"id":"other","source":"survey","text":"Earlier work reports 97.54."}
    ]);
    let finding =
        json!({"claim":"Accuracy fell to 81.32.","fact_ids":["main"],"strength":"strong"});
    let gap = json!({"claim":"Generalizes to other domains","strength":"none","fact_ids":[],"experiment":{"comparison":"new method vs frozen baseline","metric":"accuracy","falsifier":"no gain under matched budgets"}});
    let audit = ground_claims(&facts, &json!([finding, gap]));
    assert_eq!(audit["errors"], json!([]), "{audit}");
    assert_eq!(audit["claims"].as_array().unwrap().len(), 1);
    assert_eq!(audit["claims"][0]["evidence"], facts[0]["text"]);
    assert_eq!(audit["experiment_requests"][0]["claim"], gap["claim"]);
    for invalid in [
        json!({"strength":"strong"}),
        json!({"claim":"Result","strength":"moderate","fact_ids":["missing"]}),
        json!({"claim":"Claim 97.54","strength":"strong","fact_ids":["other"]}),
        json!({"claim":"Claim 97.54","strength":"strong","fact_ids":["main"]}),
        json!({"claim":"Claim","strength":"weak","fact_ids":[]}),
    ] {
        let bad = ground_claims(&facts, &json!([finding, invalid]));
        assert!(!bad["errors"].as_array().unwrap().is_empty(), "{invalid}");
    }
    assert!(!ground_claims(&facts, &json!([gap]))["errors"]
        .as_array()
        .unwrap()
        .is_empty());
}

#[test]
fn section_provenance_skips_pairwise_math_until_a_derived_value_is_needed() {
    let facts = json!([{"source":"results","text":"Effect −8.36%."}]);
    let claims = json!([{"evidence":"Effect −8.36%."}]);
    let sources = ManuscriptEvidence::new(
        &facts,
        &claims,
        "accuracy=82.10\naccuracy=71.40",
        "year={2024}",
    );
    let results = sources.section("experiments");
    assert!(results
        .unsourced(r"Compared with 2024 work, we reach 82.10\%.")
        .is_empty());
    assert!(results.results.derived.get().is_none());
    assert!(results.unsourced("The gap is 10.70.").is_empty());
    assert!(results.results.derived.get().is_some());
    let headline = sources.section("abstract");
    assert!(headline.unsourced(r"Effect −8.36\%.").is_empty());
    for bad in [r"Effect 8.36\%.", r"Effect −8.36.", r"Effect 20.24\%."] {
        assert!(!headline.unsourced(bad).is_empty(), "{bad}");
    }
}

#[test]
fn evidence_repairs_only_fill_rejected_fields_and_preserve_null_results_and_gaps() {
    let facts = json!([{"id":"r","source":"results","text":"No gain at 72%."}]);
    let rows = json!([
        {"claim":"No gain at 72%.","strength":"strong","fact_ids":["r"]},
        {"claim":"Works on unseen languages","strength":"none",
            "experiment":{"comparison":"matched baseline","metric":"accuracy","falsifier":"no gain"}},
        {"claim":"Accuracy was 72%.","strength":"moderate","fact_ids":["missing"]},
        {"claim":"Robust to noise","strength":"weak"}
    ]);
    let review = review_claims(&facts, &rows);
    assert_eq!(review.repairs.len(), 2);
    let fix = json!({"row":2,"fact_ids":["r"]});
    let plan = json!({"row":3,"experiment":{"comparison":"clean vs noisy","metric":"recall","falsifier":"lower recall"}});
    let repaired = review.apply_repairs(&json!([plan, fix]));
    assert_eq!(repaired["errors"], json!([]));
    assert_eq!(repaired["claims"][0]["claim"], rows[0]["claim"]);
    assert_eq!(repaired["claims"][1]["strength"], "moderate");
    assert_eq!(
        repaired["experiment_requests"][0]["claim"],
        rows[1]["claim"]
    );
    assert_eq!(
        repaired["experiment_requests"][1]["claim"],
        rows[3]["claim"]
    );
    for bad in [
        json!([]),
        json!([fix, fix]),
        json!([fix,{"row":3,"fact_ids":["r"]}]),
        json!([fix,plan,{"row":0,"fact_ids":[]}]),
        json!([plan,{"row":2,"fact_ids":["r"],"strength":"strong"}]),
        json!([plan,{"row":2,"fact_ids":["r"],"claim":"Huge gain."}]),
    ] {
        let refused = review.apply_repairs(&bad);
        assert_ne!(refused["errors"], json!([]), "{bad}");
        assert_eq!(refused["claims"][0]["claim"], rows[0]["claim"]);
        assert_eq!(refused["experiment_requests"][0]["claim"], rows[1]["claim"]);
    }
    let gaps = json!([rows[1]]);
    let only_gaps = review_claims(&facts, &gaps);
    assert!(only_gaps.repairs.is_empty());
    assert_ne!(only_gaps.audit["errors"], json!([]));
}

#[test]
fn dossier_quotes_must_preserve_the_local_sign_precision_and_unit() {
    let sources = std::collections::HashMap::from([(
            "results".into(),
            "Control 12. Measured 12.38%. Delta −12.38%. N=12,500. Shift 12e-3. Run 12K. Other 12.38% and 12.38 units.".into(),
        )]);
    let check = |text: &str| {
        dossier_errors(
            &json!([{"id":"x","source":"results","text":text}]),
            &sources,
        )
    };
    for partial in [
        "Measured 12",
        "Measured 12.38",
        "12.38%. N",
        "N=12",
        "Shift 12",
        "Run 12",
    ] {
        assert!(!check(partial).is_empty(), "{partial}");
    }
    for complete in [
        "Measured 12.38%",
        "−12.38%. N=12,500",
        "12.38%",
        "12.38",
        "Shift 12e-3",
        "Run 12K",
    ] {
        assert!(check(complete).is_empty(), "{complete}");
    }
}

#[test]
fn dossier_refuses_fictional_sources_duplicate_ids_and_out_of_context_numbers() {
    let facts = json!([{"id":"f","source":"results","text":"Accuracy 88.72"}]);
    let sources = std::collections::HashMap::from([(
        "results".into(),
        "Run A: Accuracy 88.72. Run B: Recall 97.36.".into(),
    )]);
    assert_eq!(dossier_errors(&facts, &sources), Vec::<String>::new());
    for bad in [
        json!([{"id":"f","source":"imaginary","text":"Accuracy 97.36"}]),
        json!([facts[0], facts[0]]),
        json!([{"id":"f","source":"results","text":"Accuracy 97.36"}]),
        json!([{"source":"results","text":"Accuracy 88.72"}]),
    ] {
        assert!(!dossier_errors(&bad, &sources).is_empty(), "{bad}");
    }
}
use serde_json::json;

#[test]
fn latex_gate_catches_bare_percent_and_unclosed_env() {
    let pct_errs = latex_syntax_errors("accuracy of 61.5% overall");
    assert!(
        pct_errs
            .iter()
            .any(|e| e.to_lowercase().contains("percent") || e.contains('%')),
        "expected bare percent diagnostic, got: {pct_errs:?}"
    );
    assert!(latex_syntax_errors("accuracy of 61.5\\% overall").is_empty());
    let env_errs = latex_syntax_errors(r"\begin{itemize} x");
    assert!(
        env_errs.iter().any(|e| e.contains("itemize")),
        "expected unclosed itemize diagnostic, got: {env_errs:?}"
    );
    assert!(latex_syntax_errors(r"\begin{itemize} x \end{itemize}").is_empty());
    assert!(latex_syntax_errors("cost $x_1$ fine").is_empty());
}

#[test]
fn provenance_traces_numbers_and_rounded_forms() {
    let sources = vec!["accuracy 0.8734 on the held-out split, 250 samples".to_string()];
    assert!(unsourced_numbers("We reach 0.873 accuracy over 250 samples.", &sources).is_empty());
    assert_eq!(
        unsourced_numbers("We reach 0.999 accuracy.", &sources),
        vec!["0.999".to_string()]
    );
}

#[test]
fn cited_keys_include_natbib_notes_and_skip_commented_out_references() {
    let text = r"Rates reached 90\% \citep*[see {Fig. 2}][pp. 3--4]{one, two}. % \cite{draft}
            \citet [also] {three} and \citeauthor{one}. \\cite{literal}
            \citep[updated in \citeyear{four}]{five}.";
    assert_eq!(cited_keys(text), ["one", "two", "three", "four", "five"]);
}

#[test]
fn cites_and_bib_keys_round_trip() {
    let text = r"Prior work \citep{vaswani2017,devlin2019} and \citet{smith2020}.";
    assert_eq!(
        cited_keys(text),
        vec!["vaswani2017", "devlin2019", "smith2020"]
    );
    let bib = "@inproceedings{vaswani2017, title={Attention}, author={Vaswani, A}, year={2017}}\n@article{devlin2019, title={BERT}, author={Devlin, J}, year={2019}}";
    let keys = bib_keys(bib);
    assert!(keys.contains("vaswani2017") && keys.contains("devlin2019"));
}

#[test]
fn latex_gate_allows_underscores_in_refs_and_math_envs() {
    let good = r"See Figure~\ref{fig:ablation_curve} and Table~\ref{tab:main_results} \citep{smith_2025}.
\begin{equation}
\mathcal{L}_{\text{total}} = \alpha_1 x_1 + \beta_2 x_2.
\end{equation}";
    assert!(
        latex_syntax_errors(good).is_empty(),
        "{:?}",
        latex_syntax_errors(good)
    );
}

#[test]
fn provenance_ignores_latex_layout_dimensions_and_cmidrule() {
    let sources = vec!["accuracy 88.4% and latency 12.3 ms".to_string()];
    let tex = r"\begin{table}[t]\centering
\renewcommand{\arraystretch}{1.15}
\resizebox{0.95\linewidth}{!}{\begin{tabular}{lcc}\toprule
\multicolumn{2}{c}{Model} & Acc \\ \cmidrule(lr){1-2}
Ours & \ref{fig:curve_1} & 88.4\% \\ \bottomrule
\end{tabular}}
\vspace{4pt}
Latency is 12.3 ms.
\end{table}";
    assert!(
        unsourced_numbers(tex, &sources).is_empty(),
        "{:?}",
        unsourced_numbers(tex, &sources)
    );
}

#[test]
fn compile_log_parser_extracts_body_pages_and_warnings() {
    let log = "(./main.tex (./sections/method.tex\n\
                   Overfull \\hbox (14.25pt too wide) in paragraph at lines 10--12\n\
                   Overfull \\hbox (0.5pt too wide) in paragraph at lines 14--15\n\
                   )\n\
                   LaTeX Warning: Reference `fig:missing' on page 3 undefined.\n\
                   Package natbib Warning: Citation `ghost2025' on page 4 undefined.\n)";
    let aux = "\\newlabel{tofu-pipeline-body-end}{{5}{9}{Conclusion}{section.5}{}}\n\\newlabel{fig:overview}{{1}{2}{A}{figure.1}{}}";
    let parsed = parse_compile_logs(log, Some(aux), None);
    assert_eq!(parsed["clean"], false);
    assert_eq!(parsed["overfull_count"], 1);
    assert_eq!(parsed["overfull_boxes"][0]["file"], "sections/method.tex");
    assert_eq!(parsed["undefined_references"], json!(["fig:missing"]));
    assert_eq!(parsed["undefined_citations"], json!(["ghost2025"]));
    assert_eq!(parsed["body_pages"], 9);
    assert_eq!(parsed["overview_page"], 2);
    let labels =
        format!("{aux}\n\\newlabel{{fig:results}}{{{{2}}{{5}}{{Scores}}{{figure.2}}{{}}}}");
    assert_eq!(
        parse_compile_logs("", Some(&labels), None)["results_page"],
        5
    );
    assert!(parsed["results_page"].is_null());
    assert!(parse_compile_logs("", None, None)["overview_page"].is_null());
}

#[test]
fn tikz_chart_escapes_labels_and_emits_coordinates() {
    let rows = parse_xy_csv("baseline,1,0.5\nours,2,0.75\njunk,row,here\n");
    assert_eq!(rows.len(), 2);
    let chart = tikz_chart(&rows, "scale {x}", "acc%");
    assert!(chart.contains("(1,0.5)"), "{chart}");
    assert!(chart.contains("(2,0.75)"), "{chart}");
    assert!(
        chart.contains("baseline") && chart.contains("ours"),
        "{chart}"
    );
    assert!(!chart.contains("scale {x}"), "{chart}");
}

#[test]
fn badness_orders_lexicographically() {
    let good =
        json!({"overall":8,"rubric":{"a":8,"b":9},"checklist":[{"pass":true}],"findings":[]});
    let worse_overall =
        json!({"overall":7,"rubric":{"a":8,"b":9},"checklist":[{"pass":true}],"findings":[]});
    let worse_checklist =
        json!({"overall":9,"rubric":{"a":9,"b":9},"checklist":[{"pass":false}],"findings":[]});
    assert!(review_badness(&good) < review_badness(&worse_overall));
    assert!(review_badness(&worse_overall) < review_badness(&worse_checklist));
}

#[test]
fn sanitizer_fixes_weak_model_latex_mistakes_idempotently() {
    let allowed: HashSet<String> = ["xiao2024".into(), "li_2024".into()].into_iter().collect();
    let messy = "```latex\n\\section{Experiments}\n\\label{sec:exp}\n\
            Our **SpecFold** achieves 82.1% accuracy (2.9× faster, ±0.8) on `long_bench` — see R&D notes \
            and KV_cache metrics \\citep{Xiao2024; li2024}.\n\
            \\begin{equation}\n\\mathbf{K}_e^\\top \\mathbf{V}_e \\le 1.\n\\end{equation}\n```";
    let clean = sanitize_section_latex(messy, &allowed);
    assert!(
        !clean.contains("```") && !clean.contains("\\section{"),
        "{clean}"
    );
    assert!(clean.contains("\\textbf{SpecFold}"), "{clean}");
    assert!(clean.contains("82.1\\%"), "{clean}");
    assert!(
        clean.contains("$\\times$") && clean.contains("$\\pm$"),
        "{clean}"
    );
    assert!(clean.contains("\\texttt{long_bench}"), "{clean}");
    assert!(clean.contains("R\\&D"), "{clean}");
    assert!(clean.contains("KV\\_cache"), "{clean}");
    assert!(clean.contains("\\citep{xiao2024, li_2024}"), "{clean}");
    assert!(
        clean.contains("\\mathbf{K}_e^\\top"),
        "math subscripts untouched: {clean}"
    );
    assert!(
        latex_syntax_errors(&clean).is_empty(),
        "sanitized output must pass syntax gate: {:?}",
        latex_syntax_errors(&clean)
    );
    // Must be idempotent!
    assert_eq!(sanitize_section_latex(&clean, &allowed), clean);

    // Must NEVER escape `&` inside `\begin{aligned}` / `\begin{cases}` / math mode!
    let aligned = "\\begin{equation}\n\\begin{aligned}\n\\|M_b\\|_F &= \\min \\|M_b - X\\|_F \\\\\n&= 0.\n\\end{aligned}\n\\end{equation}";
    let clean_aligned = sanitize_section_latex(aligned, &allowed);
    assert!(
        clean_aligned.contains("&= \\min") && !clean_aligned.contains("\\&="),
        "aligned ampersand must not be escaped: {clean_aligned}"
    );
}

#[test]
fn provenance_allows_structured_scientific_derivations_while_blocking_hallucinations() {
    let sources = vec![
            "Model: Llama-3.1-8B-Instruct, 12.5% KV cache budget, 128K context.\n\
             - Full-KV (Oracle): QA=84.8, Code=80.4, NIAH=99.8, RULER=85.4, KV Mem=16.00 GB, Latency=41.8 ms/token\n\
             - SnapKV: QA=63.4 ± 1.5, Code=65.2 ± 1.0, NIAH=79.4 ± 1.1, RULER=67.9 ± 1.1, KV Mem=2.02 GB, Latency=21.4 ms/token\n\
             - SpecFold (B=512): QA=82.1 ± 0.8, Code=76.9 ± 0.6, NIAH=97.6 ± 0.4, RULER=82.1 ± 0.6, KV Mem=2.01 GB, Latency=14.2 ms/token\n\
             - 8K: SpecFold=84.4±0.5, SnapKV=81.2±0.7\n\
             - 128K: SpecFold=82.1±0.8, SnapKV=63.4±1.5"
                .to_string(),
        ];
    // Legitimate derivations: 84.8-82.1=2.7, 82.1/84.8*100=96.8%, 16.00/2.01=7.96x,
    // 21.4/14.2=1.51x, 81.2-63.4=17.8, 84.4-81.2=3.2, 1-12.5%=0.875, 512/8192=6.25%, oracle mean 87.6.
    let valid_analysis = "SpecFold stays within 2.7 points of oracle QA (retaining 96.8\\% of QA and 95.6\\% of Code; oracle mean 87.6), \
            compresses KV memory by 7.96$\\times$, runs 1.51$\\times$ faster than SnapKV, widens its 8K lead of 3.2 points as SnapKV drops 17.8 points, \
            with discarded fraction 0.875 and 6.25\\% effective ratio at 8K.";
    assert!(
        unsourced_numbers(valid_analysis, &sources).is_empty(),
        "valid derived analysis flagged: {:?}",
        unsourced_numbers(valid_analysis, &sources)
    );
    // Hallucinated numbers MUST still be caught!
    let fabricated = "SpecFold reaches 94.7\\% accuracy at 11.3 ms/token latency.";
    let bad = unsourced_numbers(fabricated, &sources);
    assert!(
        bad.contains(&"94.7".to_string()) && bad.contains(&"11.3".to_string()),
        "{bad:?}"
    );
}

#[test]
fn provenance_allows_structural_refs_and_math_constants_but_blocks_fake_metrics() {
    let sources = vec!["LongBench 128000 context accuracy 82.1% and latency 14.2 ms".to_string()];
    let clean = "In Section 3 and Theorem 1, we show (1)~exact $\\mathcal{O}(1)$ overhead, \
            (2)~$L_2$ norm preservation over $\\sum_{i=1}^{n} \\mathbf{K}_i^\\top \\mathbf{V}_i$ with \
            $\\mathbf{\\Sigma}_r^{-1/2}$, reaching 82.1\\% at 128K context (14.2 ms, Figure 2, Eq. (4)).";
    assert!(
        unsourced_numbers(clean, &sources).is_empty(),
        "false positive on legitimate structural/math numbers: {:?}",
        unsourced_numbers(clean, &sources)
    );
    let fabricated = "In Section 3, our method reaches 94.7\\% accuracy at 128K context.";
    assert_eq!(
        unsourced_numbers(fabricated, &sources),
        vec!["94.7".to_string()]
    );
}

#[test]
fn symbol_and_label_registry_extracts_labels_and_symbols() {
    let secs = vec![json!({
        "id": "method",
        "latex": "Let $\\mathbf{K}_e$ and $\\mathcal{O}(d)$ satisfy Eq. \\label{eq:fold} and \\label{thm:gram}."
    })];
    let reg = extract_symbol_and_label_registry(&secs);
    assert_eq!(reg["defined_labels"], json!(["eq:fold", "thm:gram"]));
    assert!(reg["math_symbols"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v.as_str() == Some("\\mathbf{K}_e")));
}

#[test]
fn compile_log_parser_tracks_all_overfull_float_too_large_and_duplicate_labels() {
    let log = "(./main.tex (./sections/experiments.tex\n\
                   Overfull \\hbox (0.45pt too wide) in paragraph at lines 8--9\n\
                   Overfull \\vbox (6.2pt too high) has occurred while \\output is active\n\
                   LaTeX Warning: Float too large for page by 18.4pt on input line 42.\n\
                   LaTeX Warning: `h' float specifier changed to `ht'.\n\
                   LaTeX Warning: Label `tab:main' multiply defined.\n\
                   Missing character: There is no \u{2713} in font ptmb8t!\n\
                   )\n)";
    let aux = "\\newlabel{tofu-pipeline-body-end}{{5}{8}{Conclusion}{section.5}{}}\n";
    let parsed = parse_compile_logs(log, Some(aux), None);
    assert_eq!(parsed["overfull_count"], 1);
    assert_eq!(parsed["all_overfull_count"], 2);
    assert_eq!(parsed["overfull_vbox_count"], 1);
    assert_eq!(parsed["float_too_large"].as_array().unwrap().len(), 1);
    assert_eq!(
        parsed["float_specifier_warnings"].as_array().unwrap().len(),
        1
    );
    assert_eq!(parsed["duplicate_labels"], json!(["tab:main"]));
    assert_eq!(parsed["missing_characters"].as_array().unwrap().len(), 1);
    assert_eq!(parsed["clean"], false);
}

#[test]
fn bib_years_corpus_blocks_volume_and_page_numbers_from_sourcing_prose_metrics() {
    let bib = "@inproceedings{li2024,\n  title={SnapKV},\n  author={Li, Yuhong},\n  volume={37},\n  pages={120--145},\n  year={2024}\n}\n";
    let years_only = extract_bib_years_corpus(bib);
    let sources = vec!["LongBench accuracy 82.1%".to_string(), years_only];
    // Year 2024 from citation is allowed, while bib volume 37 and pages 145 MUST NOT source prose metrics!
    assert!(unsourced_numbers("Following 2024 baselines, we reach 82.1\\%.", &sources).is_empty());
    let leaked = unsourced_numbers("Our model gains 37 points across 145 tasks.", &sources);
    assert!(
        leaked.contains(&"37".to_string()) && leaked.contains(&"145".to_string()),
        "bib volume/pages must not source empirical prose numbers: {leaked:?}"
    );
}

#[test]
fn sanitizer_preserves_latex_quotes_and_inline_percent_comments() {
    let allowed = HashSet::new();
    let src = concat!(
        "We study ``attention'' and ``folding'' on `long_bench` at 82.1% accuracy.\n",
        "We contrast `alpha' and `beta' splits.\n",
        "\\begin{minipage}{0.48\\linewidth}\n",
        "Left panel. % inline_comment & **untouched**\n",
        "\\end{minipage}%\n",
        "\\begin{minipage}{0.48\\linewidth}\n",
        "Right panel.\n",
        "\\end{minipage}\n"
    );
    let clean = sanitize_section_latex(src, &allowed);
    assert!(
        clean.contains("``attention'' and ``folding''"),
        "LaTeX double quotes must be preserved verbatim: {clean}"
    );
    assert!(
        clean.contains(r"\texttt{long_bench}"),
        "Markdown inline code must still convert to \\texttt: {clean}"
    );
    assert!(
        clean.contains(r"82.1\%"),
        "numeric percentage must be escaped: {clean}"
    );
    assert!(
        clean.contains("`alpha' and `beta'"),
        "LaTeX single quotes must be preserved: {clean}"
    );
    assert!(
        clean.contains("\\end{minipage}%"),
        "trailing minipage % comment must not be escaped: {clean}"
    );
    assert!(
        !clean.contains("\\end{minipage}\\%"),
        "trailing minipage % must stay a comment: {clean}"
    );
    assert!(
        clean.contains("% inline_comment & **untouched**"),
        "inline % comment body must remain untouched: {clean}"
    );
    assert!(
        latex_syntax_errors(&clean).is_empty(),
        "sanitized output with inline comments must pass latex_syntax_errors: {:?}",
        latex_syntax_errors(&clean)
    );
    // Idempotency check
    assert_eq!(sanitize_section_latex(&clean, &allowed), clean);
}
