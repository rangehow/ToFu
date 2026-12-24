//! End-to-end integration tests for ToFu's native CCF-A Paper Studio:
//! 1. `paper_studio_compile_and_vision_staging_local_smoke` (always runs in `cargo test`
//!    when `pdflatex` is present): verifies `paper_frame -> paper_figure (200-DPI PNG vision)
//!    -> paper_table (200-DPI PNG vision) -> paper_algorithm -> paper_compile (multi-pass
//!    pdflatex + bibtex + pages_sheet.jpg vision) -> paper_audit`.
//! 2. `live_paper_studio_ccfa_e2e` (`#[ignore]`, opt-in live test):
//!    uses the owner's network policy and the requested provider and model with
//!    ToFu's production `ResilientStreamingProvider` +
//!    `ProductionToolPort` with vision PNG attachment and the exact baseline `experiment_results.md`
//!    + `refs.bib` benchmark.
//! 3. The separate OpenCode ACP smoke requests a text-only opening for a
//!    constructed example in a fresh workspace, then renders it with ToFu.

#![cfg(unix)]

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use tofu_core_rs::engine::cancel::CancelToken;
use tofu_core_rs::engine::ports::{ProviderRequest, ToolPort};
use tofu_core_rs::engine::provider_routing::{RouteLookup, StorageProviderResolver};
use tofu_core_rs::engine::provider_wire::{
    OwnerProviderNetwork, ResilientStreamingProvider, RetryBackoffConfig, WireEndpointTarget,
};
use tofu_core_rs::engine::tools::surface;
use tofu_core_rs::engine::tools::ProductionToolPort;
use tofu_core_rs::engine::types::{Message, ProviderOutcome, Role, ToolCall, ToolRun};
use tofu_storage_client::StorageV2Client;

const BASELINE_EXPERIMENT_RESULTS: &str = r#"# Experiment Results: Adaptive Spectral-Invariant KV Folding (SpecFold)
Model: Llama-3.1-8B-Instruct, 3 random seeds (42, 137, 2025), 12.5% KV cache budget, 128K context.

## Main Benchmark Comparison (LongBench-128K & RULER-128K)
- Full-KV (Oracle): QA=84.8, Code=80.4, NIAH=99.8, RULER=85.4, KV Mem=16.00 GB, Latency=41.8 ms/token
- StreamingLLM (xiao2024): QA=44.8 ± 1.6, Code=51.2 ± 1.4, NIAH=41.0 ± 2.1, RULER=52.1 ± 1.8, KV Mem=2.00 GB, Latency=13.5 ms/token
- H2O (zhang2023): QA=54.6 ± 1.6, Code=58.0 ± 1.2, NIAH=66.8 ± 1.5, RULER=58.4 ± 1.3, KV Mem=2.04 GB, Latency=24.8 ms/token
- SnapKV (li2024): QA=63.4 ± 1.5, Code=65.2 ± 1.0, NIAH=79.4 ± 1.1, RULER=67.9 ± 1.1, KV Mem=2.02 GB, Latency=21.4 ms/token
- SpecFold (Ours, r=32, B=512): QA=82.1 ± 0.8 (+18.7 vs SnapKV), Code=76.9 ± 0.6 (+11.7), NIAH=97.6 ± 0.4 (+18.2), RULER=82.1 ± 0.6 (+14.2), KV Mem=2.01 GB, Latency=14.2 ms/token (2.94x speedup over Full-KV)

## Context-Length Scaling (LongBench Average Accuracy %)
- 8K: SpecFold=84.4±0.5, SnapKV=81.2±0.7, H2O=79.4±0.8, StreamingLLM=71.5±0.9
- 16K: SpecFold=84.1±0.6, SnapKV=78.6±0.9, H2O=75.1±1.0, StreamingLLM=66.0±1.1
- 32K: SpecFold=83.6±0.6, SnapKV=74.3±1.1, H2O=68.8±1.2, StreamingLLM=58.2±1.3
- 64K: SpecFold=82.9±0.7, SnapKV=69.5±1.3, H2O=61.2±1.4, StreamingLLM=51.0±1.4
- 128K: SpecFold=82.1±0.8, SnapKV=63.4±1.5, H2O=54.6±1.6, StreamingLLM=44.8±1.6

## Component Ablation (RULER 32K / 128K)
- Full SpecFold: 32K=84.2±0.5, 128K=82.1±0.6
- w/o Gram-Preserving Fold (plain SVD truncation): 32K=75.8±0.8, 128K=67.3±1.1 (-14.8 on 128K)
- w/o Energy Gauge (fixed rank r=16): 32K=79.4±0.7, 128K=74.6±0.9 (-7.5 on 128K)
- Hard Eviction baseline: 32K=69.1±1.0, 128K=58.4±1.3 (-23.7 on 128K)
"#;

const BASELINE_REFS_BIB: &str = r#"@inproceedings{xiao2024,
  title={Efficient Streaming Language Models with Attention Sinks},
  author={Guangxuan Xiao and Yuandong Tian and Beidi Chen and Song Han and Mike Lewis},
  booktitle={ICLR},
  year={2024}
}
@inproceedings{zhang2023,
  title={H2O: Heavy-Hitter Oracle for Efficient Generative Inference of Large Language Models},
  author={Zhenyu Zhang and Ying Sheng and Tianyi Zhou and Tianlong Chen and Lianmin Zheng and Ruisi Cai and Zhao Song and Yuandong Tian and Christopher Re and Clark Barrett and Zhangyang Wang and Beidi Chen},
  booktitle={NeurIPS},
  year={2023}
}
@inproceedings{li2024,
  title={SnapKV: LLM Knows What You are Looking for Before Generation},
  author={Yuhong Li and Yingbing Huang and Bowen Yang and Bharat Venkitesh and Acyr Locatelli and Hanchen Ye and Tianle Cai and Patrick Lewis and Deming Chen},
  booktitle={NeurIPS},
  year={2024}
}
@inproceedings{vaswani2017,
  title={Attention Is All You Need},
  author={Ashish Vaswani and Noam Shazeer and Niki Parmar and Jakob Uszkoreit and Llion Jones and Aidan N. Gomez and Lukasz Kaiser and Illia Polosukhin},
  booktitle={NeurIPS},
  year={2017}
}
"#;

fn unique_dir(prefix: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "tofu-{prefix}-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn has_pdflatex() -> bool {
    std::process::Command::new("pdflatex")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

#[test]
fn paper_studio_compile_and_vision_staging_local_smoke() {
    if !has_pdflatex() {
        eprintln!("skipping local pdflatex smoke test: pdflatex not installed");
        return;
    }
    let ws = unique_dir("paper-studio-smoke");
    fs::write(
        ws.join("experiment_results.md"),
        BASELINE_EXPERIMENT_RESULTS,
    )
    .unwrap();
    fs::write(ws.join("refs.bib"), BASELINE_REFS_BIB).unwrap();

    let port = ProductionToolPort::new(ws.clone(), 1, "paper-smoke", None, None);
    let cancel = CancelToken::new();

    let exec = |name: &str, args: Value| -> Value {
        let call = ToolCall {
            id: format!("call_{name}"),
            name: name.to_string(),
            arguments: args.to_string(),
        };
        match port.run_in_round(&call, 1, &cancel) {
            ToolRun::Finished { output, is_error } => {
                assert!(!is_error, "{name} returned error: {output}");
                serde_json::from_str(&output).expect("valid tool JSON")
            }
            other => panic!("unexpected ToolRun for {name}: {other:?}"),
        }
    };

    // 1. Frame
    let frame = exec(
        "paper_frame",
        json!({
            "project_dir": "paper",
            "venue": "ICML 2026",
            "title": "SpecFold: Adaptive Spectral-Invariant KV Folding",
            "bib_path": "refs.bib"
        }),
    );
    assert_eq!(frame["ok"], true);

    // 2. Figure with real standalone pdflatex + 200-DPI PNG preview + auto vision staging
    let fig = exec(
        "paper_figure",
        json!({
            "out_path": "paper/figures/fig_overview.tex",
            "label": "fig:overview",
            "caption": "Paradigm contrast between hard eviction and SpecFold.",
            "spec": {
                "kind": "paradigm_contrast",
                "prior_title": "(a) Hard Eviction",
                "prior_steps": [
                    {"title": "Stream", "subtitle": "128K prefix", "role": "input"},
                    {"title": "Evict", "subtitle": "Drop tokens", "role": "failure"}
                ],
                "failure_callout": "Breaks Gram conservation",
                "ours_title": "(b) SpecFold (Ours)",
                "ours_steps": [
                    {"title": "Stream", "subtitle": "128K prefix", "role": "input"},
                    {"title": "Rank-$r$ Fold", "subtitle": "Preserves $\\mathbf{K}_e^\\top \\mathbf{V}_e$", "role": "invariant"}
                ],
                "invariant_callout": "Zero first-order logit bias"
            }
        }),
    );
    assert_eq!(fig["ok"], true, "{fig}");
    assert_eq!(fig["compiled_standalone"], true, "{fig}");
    assert_eq!(fig["attached_preview_for_vision"], true, "{fig}");
    let fig_imgs = port.drain_pending_tool_images();
    assert_eq!(fig_imgs.len(), 1, "figure PNG must be staged for vision");

    // 3. Table with real standalone PNG preview + vision staging
    let tab = exec(
        "paper_table",
        json!({
            "out_path": "paper/tables/tab_main.tex",
            "spec": {
                "caption": "Main comparison on LongBench-128K and RULER-128K.",
                "label": "tab:main",
                "wide": true,
                "columns": [
                    {"name": "QA", "higher_is_better": true, "decimals": 1},
                    {"name": "Latency (ms)", "higher_is_better": false, "decimals": 1}
                ],
                "rows": [
                    {"method": "Full-KV (Oracle)", "is_oracle": true, "cells": [84.8, 41.8]},
                    {"method": "SnapKV", "citation": "li2024", "rule_before": true, "cells": [{"value": 63.4, "std": 1.5}, 21.4]},
                    {"method": "SpecFold (Ours)", "is_ours": true, "rule_before": true, "cells": [{"value": 82.1, "std": 0.8, "delta": 18.7}, 14.2]}
                ]
            }
        }),
    );
    assert_eq!(tab["ok"], true, "{tab}");
    assert_eq!(tab["attached_preview_for_vision"], true, "{tab}");
    assert_eq!(port.drain_pending_tool_images().len(), 1);

    // 4. Write grounded sections (intentionally containing weak-model bare `%` and `×` to test auto_sanitize!)
    fs::write(
        ws.join("paper/sections/abstract.tex"),
        "Long-context inference is bottlenecked by linear KV cache growth. SpecFold preserves the Gram operator and achieves 82.1% QA accuracy (+18.7 over SnapKV) at 14.2 ms/token (2.94× faster than Full-KV).",
    )
    .unwrap();
    fs::write(
        ws.join("paper/sections/introduction.tex"),
        format!(
            "Serving 128K-token transformers requires 16.00 GB KV memory \\citep{{xiao2024,zhang2023,li2024,vaswani2017}}. Figure~\\ref{{fig:overview}} contrasts hard eviction with SpecFold.\n\n{}",
            fig["include_snippet"].as_str().unwrap()
        ),
    )
    .unwrap();
    fs::write(
        ws.join("paper/sections/method.tex"),
        "Let $\\mathbf{K}_e, \\mathbf{V}_e$ denote an evicted chunk of size $B=512$ and rank $r=32$.\n\\begin{equation}\n\\widehat{\\mathbf{K}}_r = \\mathbf{Q}_r \\mathbf{\\Sigma}_r^{1/2}, \\quad \\widehat{\\mathbf{V}}_r = \\mathbf{\\Sigma}_r^{-1/2} \\mathbf{Q}_r^\\top \\mathbf{K}_e^\\top \\mathbf{V}_e.\n\\label{eq:fold}\n\\end{equation}\n",
    )
    .unwrap();
    fs::write(
        ws.join("paper/sections/experiments.tex"),
        "Table~\\ref{tab:main} shows SpecFold reaches 82.1% QA (+18.7 over SnapKV \\citep{li2024}) at 14.2 ms/token because Gram folding prevents bridge-key eviction.\n\\input{tables/tab_main.tex}\n",
    )
    .unwrap();
    fs::write(
        ws.join("paper/sections/related_work.tex"),
        "StreamingLLM \\citep{xiao2024}, H2O \\citep{zhang2023}, and SnapKV \\citep{li2024} retain heavy hitters.",
    )
    .unwrap();
    fs::write(
        ws.join("paper/sections/limitations.tex"),
        "Spectral folding assumes low-rank key spectra.",
    )
    .unwrap();
    fs::write(
        ws.join("paper/sections/conclusion.tex"),
        "SpecFold achieves 97.6% NIAH at 12.5% KV memory.",
    )
    .unwrap();

    // 5. Compile locally with auto-sanitization + multi-pass pdflatex/bibtex + contact sheet vision staging!
    let compiled = exec("paper_compile", json!({"project_dir": "paper"}));
    assert_eq!(compiled["ok"], true, "{compiled}");
    assert_eq!(compiled["clean_qa"], true, "{compiled}");
    assert_eq!(compiled["compile_qa"]["overfull_count"], 0, "{compiled}");
    assert_eq!(
        compiled["compile_qa"]["undefined_references"],
        json!([]),
        "{compiled}"
    );
    assert_eq!(
        compiled["compile_qa"]["undefined_citations"],
        json!([]),
        "{compiled}"
    );
    assert_eq!(compiled["attached_sheet_for_vision"], true, "{compiled}");
    assert_eq!(port.drain_pending_tool_images().len(), 1);
    assert!(ws.join("paper/main.pdf").is_file());

    // 6. Full CCF-A Audit
    let audit = exec(
        "paper_audit",
        json!({
            "project_dir": "paper",
            "source_files": ["experiment_results.md"],
            "required_arms": ["SnapKV", "SpecFold"]
        }),
    );
    assert_eq!(audit["ready_for_submission"], true, "{audit}");

    let _ = fs::remove_dir_all(&ws);
}

#[test]
#[ignore = "Explicit OpenCode ACP text call with TOFU_LIVE_MODEL=provider/model and local TeX"]
fn live_opencode_acp_paper_opening() {
    use tofu_agent_runtime::{
        acp::{AcpRuntime, OPENCODE_DRIVER},
        RuntimeBinding, TurnRequest, TurnStatus,
    };
    use tofu_research::research::{document, figures, venue};
    assert!(has_pdflatex(), "local TeX required for this test");
    let model = std::env::var("TOFU_LIVE_MODEL").expect("specify the OpenCode provider/model");
    assert!(model
        .split_once('/')
        .is_some_and(|(p, m)| !p.is_empty() && !m.is_empty()));
    let ws = unique_dir("opencode-opening");
    let workspace = ws.to_string_lossy().into_owned();
    let mut runtime = AcpRuntime::new(RuntimeBinding {
        runtime_instance_id: "paper-opening".into(),
        driver: OPENCODE_DRIVER.into(),
        environment_id: "local".into(),
        executable: String::new(),
        cwd: workspace.clone(),
        model_provider: "opencode".into(),
        options: Default::default(),
    })
    .unwrap();
    let session = runtime
        .open_session("", &workspace, &Default::default())
        .unwrap();
    let source = "Constructed example. A gets 2 of 2 and 0 of 8 correct. B gets 0 of 2 and 4 of 8. Averaging test sets equally gives A 50% and B 25%. Pooling examples gives A 20% and B 40%.";
    let schema = r#"{"title":"","abstract":"","introduction":"","figure1_caption":"","figure1_spec":{"kind":"paradigm_contrast","prior_title":"","prior_steps":[{"title":"","role":"input"},{"title":"","role":"failure"}],"failure_callout":"","ours_title":"","ours_steps":[{"title":"","role":"input"},{"title":"","role":"novel"}],"invariant_callout":""}}"#;
    let request = TurnRequest {
        model,
        text: format!("No tools or file access. Return only one JSON object with plain text, no TeX or markdown. Write an English methods note opening on why rankings reverse, and when to use each average. Use the same short input label on both paths. Include each pair of percentages and its winner on its path. No caption prefix. Use only these observations.\n{source}\nSchema\n{schema}"),
        workspace,
        approval_policy: "never".into(),
        local_images: Vec::new(),
        metadata: Default::default(),
    };
    let result = runtime.run_turn(&session, &request, &mut |_| {});
    let _ = runtime.close_session(&session);
    runtime.close();
    let result = result.unwrap();
    assert_eq!(result.status, TurnStatus::Completed);
    let draft: Value = serde_json::from_str(&result.text).expect("a raw JSON draft");
    let plain = |key: &str| {
        let text = draft[key]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .expect(key);
        assert!(!text.contains(['\\', '$']), "plain text expected");
        figures::tex_escape(text)
    };
    let spec = draft["figure1_spec"].to_string();
    assert!(!spec.contains(['\\', '$']));
    for accuracy in ["50%", "25%", "20%", "40%"] {
        assert!(spec.contains(accuracy), "opening omitted {accuracy}");
    }
    assert!(!draft["figure1_caption"]
        .as_str()
        .unwrap()
        .contains(['\\', '$']));
    let opening = document::opening_figure(&draft, &json!({"sources_text":source}))
        .unwrap()
        .unwrap();
    let float = figures::wrap_figure_float(
        "overview.tex",
        &opening.caption,
        "fig:overview",
        opening.wide,
    );
    let paper = ws.join("paper");
    fs::create_dir(&paper).unwrap();
    fs::write(ws.join("draft.json"), result.text).unwrap();
    fs::write(paper.join("overview.tex"), opening.tex).unwrap();
    let main = venue::frame_fallback_ccfa_tex(
        "ACL",
        &plain("title"),
        "Constructed example",
        &plain("abstract"),
        &format!(
            "{float}\n\\section{{Introduction}}\n{}",
            plain("introduction")
        ),
        "",
        &figures::figure_preamble_packages(figures::PalettePreset::Editorial),
        true,
    );
    fs::write(paper.join("main.tex"), main).unwrap();
    let (output, _) = tofu_core_rs::engine::tools::paper_studio::run_paper_studio_tool(
        &ws,
        1,
        "paper_compile",
        &json!({"project_dir":"paper","attach_sheet":false}),
    )
    .unwrap();
    let qa: Value = serde_json::from_str(&output).unwrap();
    assert_eq!(qa["ok"], true, "{qa}");
    assert_eq!(qa["compile_qa"]["overfull_count"], 0, "{qa}");
    assert!(paper.join("main.pdf").is_file());
    eprintln!("OpenCode opening compiled in {}", paper.display());
}

#[test]
#[ignore = "Live paper authoring with TOFU_LIVE_DATA_ROOT and TOFU_LIVE_MODEL"]
fn live_paper_studio_ccfa_e2e() {
    let data_root =
        PathBuf::from(std::env::var_os("TOFU_LIVE_DATA_ROOT").expect("TOFU_LIVE_DATA_ROOT"));
    let storage_cfg_path = data_root.join("native-storage-connection.json");
    let storage_cfg = tofu_storage_client::read_connection_file(&storage_cfg_path)
        .expect("read native-storage-connection.json");
    let owner_id = storage_cfg.owner_id;
    let client = Arc::new(StorageV2Client::new(storage_cfg).expect("connect StorageV2Client"));
    let config_dir = if data_root.join("config").is_dir() {
        data_root.join("config")
    } else {
        data_root.clone()
    };
    let transport = OwnerProviderNetwork::new(owner_id, config_dir.clone())
        .expect("owner network policy")
        .transport;
    let resolver = StorageProviderResolver::for_storage_client(Arc::clone(&client), config_dir);

    let model = std::env::var("TOFU_LIVE_MODEL").expect("TOFU_LIVE_MODEL");
    let provider_id =
        std::env::var("TOFU_LIVE_PROVIDER").unwrap_or_else(|_| "opencode_go".to_string());
    let mut lookup = RouteLookup::for_model(owner_id, &model);
    lookup.preferred_provider_id = Some(provider_id.clone());
    let mut resolved = resolver
        .resolve_all(&lookup)
        .expect("resolve configured provider");
    resolved.retain(|r| r.provider_id == provider_id);
    assert!(
        !resolved.is_empty(),
        "no authorized route found for {provider_id}/{model}"
    );
    eprintln!(
        "LIVE ROUTE RESOLVED: provider={} wire_model={} max_out={:?}",
        resolved[0].provider_id, resolved[0].wire_model_id, resolved[0].max_output_tokens
    );

    let out_ws = std::env::var("TOFU_LIVE_OUT_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| unique_dir("paper-studio-live"));
    fs::create_dir_all(&out_ws).unwrap();
    fs::write(
        out_ws.join("experiment_results.md"),
        BASELINE_EXPERIMENT_RESULTS,
    )
    .unwrap();
    fs::write(out_ws.join("refs.bib"), BASELINE_REFS_BIB).unwrap();
    eprintln!("LIVE WORKSPACE: {}", out_ws.display());

    // Build real ProductionToolPort + exact project-workspace Paper Studio tool subset
    let catalog = surface::all_tool_specifications();
    let tool_names = [
        "read_file",
        "write_file",
        "edit_file",
        "inspect_image",
        "paper_frame",
        "paper_figure",
        "paper_table",
        "paper_algorithm",
        "paper_compile",
        "paper_audit",
    ];
    let tools: Vec<Value> = tool_names
        .iter()
        .filter_map(|n| catalog.get(*n).cloned())
        .collect();

    let targets: Vec<WireEndpointTarget> = resolved
        .into_iter()
        .map(|r| WireEndpointTarget::from_resolved(r, 16_384))
        .collect();
    let mut routes = HashMap::new();
    routes.insert(model.clone(), targets);

    let provider = ResilientStreamingProvider {
        routes,
        transport,
        retry: RetryBackoffConfig::default(),
        temperature: Some(0.2),
        tools: Some(tools),
        reasoning: Some(json!({"effort": "low"})),
        lineage: "live-paper-studio-test".into(),
        working_dir: out_ws.to_string_lossy().into_owned(),
        trace_id: "live-paper-studio-test".into(),
        sleep_fn: None,
        circuit_breaker: None,
        wire_extras: None,
        oauth_manager: None,
        owner_user_id: owner_id,
        lazy_fallback_routes: None,
    };

    let port = ProductionToolPort::new(out_ws.clone(), owner_id, "live-paper-studio", None, None);
    let cancel = CancelToken::new();

    let system_prompt = format!(
        "You are an expert CCF-A ML researcher authoring an ICML 2026 main-conference submission inside this workspace.\n\n\
         {}\n\n\
         IMPORTANT EFFICIENCY RULE: Follow the 7 steps cleanly without wasting rounds — batch independent figure/table/section tool calls in parallel when possible!",
        surface::PAPER_WORKFLOW_GUIDE
    );
    let user_prompt = "\
        Read `experiment_results.md` and `refs.bib` in the workspace, then author a complete, publication-grade ICML 2026 CCF-A conference paper on `SpecFold: Adaptive Spectral-Invariant KV Folding for Long-Context Compression` inside `paper/`.\n\
        Requirements:\n\
        1. Use `paper_frame` (`project_dir: \"paper\"`, `venue: \"ICML 2026\"`, `bib_path: \"refs.bib\"`).\n\
        2. Create at least 4 pure-vector figures via `paper_figure`:\n\
           - `paper/figures/fig_overview.tex` (`composite` or `paradigm_contrast`, label `fig:overview`)\n\
           - `paper/figures/fig_arch.tex` (`architecture_flow` or `staged_pipeline`, label `fig:arch`)\n\
           - `paper/figures/fig_scaling.tex` (`line` chart of 8K–128K Context-Length Scaling from `experiment_results.md` with the reported spread, only for arms actually present in the scaling series, label `fig:scaling`)\n\
           - `paper/figures/fig_ablation.tex` (`bar` chart of 32K vs 128K Component Ablation with error bars, label `fig:ablation`)\n\
        3. Create the main `booktabs` comparison table (`paper/tables/tab_main.tex`, label `tab:main`) via `paper_table` with `is_oracle: true` on Full-KV, `is_ours: true` on SpecFold, `±` std, and deltas, PLUS `paper_algorithm` (`alg:specfold`) AND a Key Insight `takeaway_box`.\n\
        4. Label the data as a synthetic test fixture, preserve uncertainty labels exactly as supplied, and state evidence gaps. Write sections (`method.tex` with numbered equations and only provable claims, `experiments.tex`, `introduction.tex`, `related_work.tex`, `limitations.tex`, `conclusion.tex`, `abstract.tex`) referencing EVERY figure, table, and algorithm, with ZERO invented numbers and ZERO AI-slop.\n\
        5. Compile with `paper_compile`, visually inspect the attached contact sheet, run `paper_audit` with `source_files: [\"experiment_results.md\"]`, and fix any errors before finishing!";

    let mut messages = vec![
        Message::text(Role::System, &system_prompt),
        Message::text(Role::User, user_prompt),
    ];

    let started = Instant::now();
    let mut tool_calls_log: Vec<String> = Vec::new();
    let mut final_text = String::new();

    for round in 1..=26usize {
        let req = ProviderRequest::new(model.clone(), messages.clone(), round as u32, true);
        let (outcome, attempts) = provider.stream_with_stats(&req, &mut |_| {}, &cancel);
        match outcome {
            ProviderOutcome::Completed {
                text,
                reasoning_blocks,
                tool_calls,
                usage: _,
                finish_reason,
            } => {
                let thinking_len: usize = reasoning_blocks
                    .iter()
                    .filter_map(|b| b.text.as_deref())
                    .map(str::len)
                    .sum();
                eprintln!(
                    "[Round {round:02}] attempts={attempts} finish={finish_reason} text_len={} thinking_len={thinking_len} tool_calls={}",
                    text.len(),
                    tool_calls.len()
                );
                let mut asst = Message::text(Role::Assistant, &text);
                asst.reasoning_blocks = reasoning_blocks;
                asst.tool_calls = tool_calls.clone();
                messages.push(asst);
                if tool_calls.is_empty() {
                    final_text = text;
                    break;
                }
                for tc in &tool_calls {
                    assert!(
                        tool_names.contains(&tc.name.as_str()),
                        "unexpected live tool"
                    );
                    eprintln!("   -> TOOL: {} (args {}B)", tc.name, tc.arguments.len());
                    tool_calls_log.push(tc.name.clone());
                    let (out_str, is_err) = match port.run_in_round(tc, round as u32, &cancel) {
                        ToolRun::Finished { output, is_error } => (output, is_error),
                        other => (format!("unexpected tool outcome: {other:?}"), true),
                    };
                    if is_err {
                        eprintln!(
                            "      [ERR] {}",
                            out_str.chars().take(240).collect::<String>()
                        );
                    } else {
                        eprintln!(
                            "      [OK]  {}",
                            out_str.chars().take(200).collect::<String>()
                        );
                    }
                    messages.push(Message::tool_result(&tc.id, &out_str));
                }
                // Inject any staged PNG previews / multi-page contact sheet right into vision context!
                let pending_imgs = port.drain_pending_tool_images();
                if !pending_imgs.is_empty() {
                    let captions: Vec<String> =
                        pending_imgs.iter().map(|(c, _)| c.clone()).collect();
                    let imgs = pending_imgs.into_iter().map(|(_, img)| img).collect();
                    eprintln!(
                        "   -> ATTACHED {} VISION IMAGE(S): {:?}",
                        captions.len(),
                        captions
                    );
                    let mut img_msg = Message::text(
                        Role::User,
                        format!(
                            "[Auto-attached visual previews for inspection: {}]",
                            captions.join(", ")
                        ),
                    );
                    img_msg.images = imgs;
                    img_msg.is_meta = true;
                    messages.push(img_msg);
                }
            }
            ProviderOutcome::HttpError { status, detail, .. } => {
                let region =
                    tofu_core_rs::engine::provider_wire::is_region_restriction(status, &detail);
                let kind = if region { "RegionError" } else { "HTTP error" };
                panic!(
                    "{provider_id}/{model} round {round}, attempts={attempts}: {kind} ({status})"
                );
            }
            _ => panic!("incomplete provider response on round {round} for {provider_id}/{model}"),
        }
    }

    eprintln!(
        "LIVE RUN DONE in {:.1}s | total tool calls: {} ({:?}) | final_text len: {}",
        started.elapsed().as_secs_f64(),
        tool_calls_log.len(),
        tool_calls_log,
        final_text.len()
    );

    // Recompile from source and check the artifact independently of model claims.
    let pdf_path = out_ws.join("paper/main.pdf");
    assert!(
        pdf_path.is_file(),
        "{provider_id}/{model} must produce paper/main.pdf! Workspace contents: {:?}",
        list_tree(&out_ws)
    );
    let (compile_out, _) = tofu_core_rs::engine::tools::paper_studio::run_paper_studio_tool(
        &out_ws,
        owner_id,
        "paper_compile",
        &json!({"project_dir": "paper", "attach_sheet": false}),
    )
    .unwrap();
    let compile_v: Value = serde_json::from_str(&compile_out).unwrap();
    eprintln!("INDEPENDENT COMPILE QA: {compile_v}");
    assert_eq!(compile_v["ok"], true, "{compile_v}");
    assert_eq!(compile_v["compile_qa"]["overfull_count"], 0, "{compile_v}");
    assert_eq!(
        compile_v["compile_qa"]["undefined_references"],
        json!([]),
        "{compile_v}"
    );
    assert_eq!(
        compile_v["compile_qa"]["undefined_citations"],
        json!([]),
        "{compile_v}"
    );
    assert!(
        compile_v["body_pages"].as_u64().unwrap_or(0) >= 3,
        "Expected substantive multi-page CCF-A paper (>=3 body pages), got: {compile_v}"
    );

    let (audit_out, _) = tofu_core_rs::engine::tools::paper_studio::run_paper_studio_tool(
        &out_ws,
        owner_id,
        "paper_audit",
        &json!({
            "project_dir": "paper",
            "source_files": ["experiment_results.md"],
            "required_arms": ["StreamingLLM", "H2O", "SnapKV", "SpecFold"]
        }),
    )
    .unwrap();
    let audit_v: Value = serde_json::from_str(&audit_out).unwrap();
    eprintln!("INDEPENDENT CCF-A AUDIT: {audit_v}");
    assert_eq!(
        audit_v["ready_for_submission"], true,
        "Paper failed CCF-A readiness audit: {audit_v}"
    );
}

fn list_tree(root: &Path) -> Vec<String> {
    let mut out = Vec::new();
    fn walk(base: &Path, dir: &Path, out: &mut Vec<String>) {
        if let Ok(entries) = fs::read_dir(dir) {
            for e in entries.flatten() {
                let p = e.path();
                if p.is_dir() {
                    walk(base, &p, out);
                } else {
                    out.push(
                        p.strip_prefix(base)
                            .unwrap_or(&p)
                            .to_string_lossy()
                            .to_string(),
                    );
                }
            }
        }
    }
    walk(root, root, &mut out);
    out.sort();
    out
}
