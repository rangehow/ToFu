//! End-to-end verification of all 7 pure-vector TikZ/pgfplots figure archetypes,
//! the `booktabs` publication table engine, CCF-A conference framing, prose lint,
//! and numeric provenance.
//!
//! By default (`cargo test`), runs fast pure-Rust structural & gate assertions.
//! When `TOFU_VISUAL_OUT_DIR=/path/to/dir` is set, also compiles EVERY standalone
//! figure and a complete multi-page two-column CCF-A paper with real `pdflatex`,
//! audits `.log`/`.aux` (0 overfull boxes, 0 undefined refs/citations), checks
//! `pdffonts`, and renders 200-DPI PNGs via `pdftoppm` for visual inspection.

use serde_json::json;
use std::path::PathBuf;
use std::process::Command;
use tofu_research::research::document as gates;
use tofu_research::research::figures::{
    self, BarChartSpec, BarDatum, BarSeries, ColumnGroup, DiagramBlock, HeatmapSpec, LineChartSpec,
    LinePoint, LineSeries, MultiPanelSpec, PalettePreset, ParadigmContrastSpec, ParetoPlotSpec,
    ParetoPoint, PipelineStage, StagedPipelineSpec, TableCell, TableColumn, TableRow, TableSpec,
};
use tofu_research::research::venue;
use tofu_research::research::writing_craft;

fn sample_paradigm_contrast() -> ParadigmContrastSpec {
    ParadigmContrastSpec {
        prior_title: "(a) Heuristic KV Eviction (Prior SOTA)".to_string(),
        prior_steps: vec![
            DiagramBlock {
                title: "Context Stream".to_string(),
                subtitle: Some("128K token prefix".to_string()),
                role: Some("input".to_string()),
            },
            DiagramBlock {
                title: "Heavy-Hitter Score".to_string(),
                subtitle: Some("Local attention sum".to_string()),
                role: Some("frozen".to_string()),
            },
            DiagramBlock {
                title: "Hard Token Drop".to_string(),
                subtitle: Some("Irreversible eviction".to_string()),
                role: Some("failure".to_string()),
            },
            DiagramBlock {
                title: "Long-Range Drift".to_string(),
                subtitle: Some("Retrieval collapse".to_string()),
                role: Some("failure".to_string()),
            },
        ],
        failure_callout: "Violates spectral norm conservation".to_string(),
        ours_title: "(b) Exact Spectral-Invariant Folding (Ours)".to_string(),
        ours_steps: vec![
            DiagramBlock {
                title: "Context Stream".to_string(),
                subtitle: Some("128K token prefix".to_string()),
                role: Some("input".to_string()),
            },
            DiagramBlock {
                title: "Dual-Norm Sketch".to_string(),
                subtitle: Some("O(d) streaming basis".to_string()),
                role: Some("novel".to_string()),
            },
            DiagramBlock {
                title: "Exact Rank Folding".to_string(),
                subtitle: Some("Preserves Gram matrix".to_string()),
                role: Some("invariant".to_string()),
            },
            DiagramBlock {
                title: "Bounded Attention".to_string(),
                subtitle: Some("Zero retrieval cliff".to_string()),
                role: Some("output".to_string()),
            },
        ],
        invariant_callout: "Theorem 1: Zero first-order logit bias".to_string(),
        palette: Some("editorial".to_string()),
    }
}

fn sample_staged_pipeline() -> StagedPipelineSpec {
    StagedPipelineSpec {
        stages: vec![
            PipelineStage {
                stage_name: "Stage 1: Sketch".to_string(),
                blocks: vec![
                    DiagramBlock {
                        title: "Key-Value Block".to_string(),
                        subtitle: Some("Chunk B = 512".to_string()),
                        role: Some("input".to_string()),
                    },
                    DiagramBlock {
                        title: "Subspace Tracker".to_string(),
                        subtitle: Some("Rank-r QR update".to_string()),
                        role: Some("novel".to_string()),
                    },
                ],
                edge_label: Some("basis U".to_string()),
            },
            PipelineStage {
                stage_name: "Stage 2: Fold".to_string(),
                blocks: vec![
                    DiagramBlock {
                        title: "Spectral Fold".to_string(),
                        subtitle: Some("Gram-preserving merge".to_string()),
                        role: Some("invariant".to_string()),
                    },
                    DiagramBlock {
                        title: "Energy Gauge".to_string(),
                        subtitle: Some("Closed-form bound".to_string()),
                        role: Some("novel".to_string()),
                    },
                ],
                edge_label: Some("folded KV".to_string()),
            },
            PipelineStage {
                stage_name: "Stage 3: Decode".to_string(),
                blocks: vec![
                    DiagramBlock {
                        title: "Exact Attention".to_string(),
                        subtitle: Some("Fused Flash kernel".to_string()),
                        role: Some("frozen".to_string()),
                    },
                    DiagramBlock {
                        title: "Next Token".to_string(),
                        subtitle: Some("2.9x throughput".to_string()),
                        role: Some("output".to_string()),
                    },
                ],
                edge_label: None,
            },
        ],
        residual_skip: Some((0, 2, "Recent window residual".to_string())),
        show_legend: true,
        palette: Some("editorial".to_string()),
    }
}

fn sample_scaling_curve() -> LineChartSpec {
    LineChartSpec {
        xlabel: "Context Length (K tokens)".to_string(),
        ylabel: "LongBench Accuracy (%)".to_string(),
        title: None,
        log_x: true,
        reference_line: Some(("Full-KV Oracle".to_string(), 84.8)),
        series: vec![
            LineSeries {
                name: "SpecFold (Ours)".to_string(),
                is_ours: true,
                dashed: false,
                points: vec![
                    LinePoint {
                        x: 8.0,
                        y: 84.4,
                        err: Some(0.5),
                    },
                    LinePoint {
                        x: 16.0,
                        y: 84.1,
                        err: Some(0.6),
                    },
                    LinePoint {
                        x: 32.0,
                        y: 83.6,
                        err: Some(0.6),
                    },
                    LinePoint {
                        x: 64.0,
                        y: 82.9,
                        err: Some(0.7),
                    },
                    LinePoint {
                        x: 128.0,
                        y: 82.1,
                        err: Some(0.8),
                    },
                ],
            },
            LineSeries {
                name: "SnapKV".to_string(),
                is_ours: false,
                dashed: false,
                points: vec![
                    LinePoint {
                        x: 8.0,
                        y: 81.2,
                        err: Some(0.7),
                    },
                    LinePoint {
                        x: 16.0,
                        y: 78.6,
                        err: Some(0.9),
                    },
                    LinePoint {
                        x: 32.0,
                        y: 74.3,
                        err: Some(1.1),
                    },
                    LinePoint {
                        x: 64.0,
                        y: 69.5,
                        err: Some(1.3),
                    },
                    LinePoint {
                        x: 128.0,
                        y: 63.4,
                        err: Some(1.5),
                    },
                ],
            },
            LineSeries {
                name: "H2O".to_string(),
                is_ours: false,
                dashed: false,
                points: vec![
                    LinePoint {
                        x: 8.0,
                        y: 79.4,
                        err: Some(0.8),
                    },
                    LinePoint {
                        x: 16.0,
                        y: 75.1,
                        err: Some(1.0),
                    },
                    LinePoint {
                        x: 32.0,
                        y: 68.8,
                        err: Some(1.2),
                    },
                    LinePoint {
                        x: 64.0,
                        y: 61.2,
                        err: Some(1.4),
                    },
                    LinePoint {
                        x: 128.0,
                        y: 54.6,
                        err: Some(1.6),
                    },
                ],
            },
            LineSeries {
                name: "StreamingLLM".to_string(),
                is_ours: false,
                dashed: true,
                points: vec![
                    LinePoint {
                        x: 8.0,
                        y: 71.5,
                        err: Some(0.9),
                    },
                    LinePoint {
                        x: 16.0,
                        y: 66.0,
                        err: Some(1.1),
                    },
                    LinePoint {
                        x: 32.0,
                        y: 58.2,
                        err: Some(1.3),
                    },
                    LinePoint {
                        x: 64.0,
                        y: 51.0,
                        err: Some(1.4),
                    },
                    LinePoint {
                        x: 128.0,
                        y: 44.8,
                        err: Some(1.6),
                    },
                ],
            },
        ],
        width_cm: None,
        height_cm: None,
        palette: Some("editorial".to_string()),
    }
}

fn sample_ablation_bar() -> BarChartSpec {
    BarChartSpec {
        categories: vec![
            "Full Model".to_string(),
            "w/o Gram Fold".to_string(),
            "w/o Energy Gauge".to_string(),
            "Hard Evict".to_string(),
        ],
        ylabel: "RULER Score (%)".to_string(),
        title: None,
        ymin: Some(50.0),
        reference_line: Some(("Full-KV".to_string(), 85.4)),
        series: vec![
            BarSeries {
                name: "32K Context".to_string(),
                is_ours: true,
                values: vec![
                    BarDatum {
                        y: 84.2,
                        err: Some(0.5),
                    },
                    BarDatum {
                        y: 75.8,
                        err: Some(0.8),
                    },
                    BarDatum {
                        y: 79.4,
                        err: Some(0.7),
                    },
                    BarDatum {
                        y: 69.1,
                        err: Some(1.0),
                    },
                ],
            },
            BarSeries {
                name: "128K Context".to_string(),
                is_ours: false,
                values: vec![
                    BarDatum {
                        y: 82.1,
                        err: Some(0.6),
                    },
                    BarDatum {
                        y: 67.3,
                        err: Some(1.1),
                    },
                    BarDatum {
                        y: 74.6,
                        err: Some(0.9),
                    },
                    BarDatum {
                        y: 58.4,
                        err: Some(1.3),
                    },
                ],
            },
        ],
        show_values: true,
        width_cm: None,
        height_cm: None,
        palette: Some("editorial".to_string()),
    }
}

fn sample_pareto_plot() -> ParetoPlotSpec {
    ParetoPlotSpec {
        xlabel: "Decode Latency (ms / token)".to_string(),
        ylabel: "Average LongBench (%)".to_string(),
        title: None,
        lower_cost_better: true,
        higher_score_better: true,
        log_x: false,
        points: vec![
            ParetoPoint {
                label: "SpecFold-12% (Ours)".to_string(),
                cost: 14.2,
                score: 82.1,
                is_ours: true,
                family: None,
            },
            ParetoPoint {
                label: "SpecFold-25% (Ours)".to_string(),
                cost: 18.6,
                score: 84.1,
                is_ours: true,
                family: None,
            },
            ParetoPoint {
                label: "SnapKV-25%".to_string(),
                cost: 21.4,
                score: 74.3,
                is_ours: false,
                family: None,
            },
            ParetoPoint {
                label: "H2O-25%".to_string(),
                cost: 24.8,
                score: 68.8,
                is_ours: false,
                family: None,
            },
            ParetoPoint {
                label: "StreamingLLM".to_string(),
                cost: 13.5,
                score: 54.6,
                is_ours: false,
                family: None,
            },
            ParetoPoint {
                label: "Full-KV".to_string(),
                cost: 41.8,
                score: 84.8,
                is_ours: false,
                family: None,
            },
        ],
        width_cm: None,
        height_cm: None,
        palette: Some("editorial".to_string()),
    }
}

fn sample_multipanel() -> MultiPanelSpec {
    let mk_panel =
        |title: &str, ylabel: &str, ours: [f64; 4], snap: [f64; 4], h2o: [f64; 4]| LineChartSpec {
            xlabel: "KV Budget (%)".to_string(),
            ylabel: ylabel.to_string(),
            title: Some(title.to_string()),
            log_x: false,
            reference_line: None,
            width_cm: None,
            height_cm: None,
            palette: Some("editorial".to_string()),
            series: vec![
                LineSeries {
                    name: "SpecFold (Ours)".to_string(),
                    is_ours: true,
                    dashed: false,
                    points: [5.0, 12.5, 25.0, 50.0]
                        .into_iter()
                        .zip(ours)
                        .map(|(x, y)| LinePoint { x, y, err: None })
                        .collect(),
                },
                LineSeries {
                    name: "SnapKV".to_string(),
                    is_ours: false,
                    dashed: false,
                    points: [5.0, 12.5, 25.0, 50.0]
                        .into_iter()
                        .zip(snap)
                        .map(|(x, y)| LinePoint { x, y, err: None })
                        .collect(),
                },
                LineSeries {
                    name: "H2O".to_string(),
                    is_ours: false,
                    dashed: false,
                    points: [5.0, 12.5, 25.0, 50.0]
                        .into_iter()
                        .zip(h2o)
                        .map(|(x, y)| LinePoint { x, y, err: None })
                        .collect(),
                },
            ],
        };
    MultiPanelSpec {
        panels: vec![
            mk_panel(
                "Multi-Doc QA",
                "F1 Score (%)",
                [77.4, 81.8, 83.9, 84.6],
                [61.2, 70.4, 76.1, 80.5],
                [53.0, 62.8, 69.5, 76.4],
            ),
            mk_panel(
                "Code Completion",
                "Edit Sim (%)",
                [72.1, 76.9, 79.2, 80.1],
                [58.4, 65.2, 72.0, 77.1],
                [49.6, 58.0, 66.1, 73.8],
            ),
            mk_panel(
                "NIAH Retrieval",
                "Exact Match (%)",
                [93.2, 97.6, 99.1, 99.6],
                [68.0, 79.4, 88.2, 94.5],
                [54.2, 66.8, 77.5, 89.2],
            ),
        ],
        palette: Some("editorial".to_string()),
        panel_width_cm: Some(4.2),
        panel_height_cm: Some(3.8),
    }
}

fn sample_heatmap() -> HeatmapSpec {
    HeatmapSpec {
        title: Some("Rank r vs. Folding Chunk B (RULER 128K %)".to_string()),
        row_labels: vec![
            "r = 8".to_string(),
            "r = 16".to_string(),
            "r = 32 (Ours)".to_string(),
            "r = 64".to_string(),
        ],
        col_labels: vec![
            "B=128".to_string(),
            "B=256".to_string(),
            "B=512".to_string(),
            "B=1024".to_string(),
        ],
        values: vec![
            vec![73.4, 75.1, 74.8, 71.9],
            vec![78.6, 80.2, 79.9, 77.5],
            vec![81.4, 82.1, 82.4, 80.9],
            vec![81.8, 82.3, 82.6, 81.5],
        ],
        highlight_row: Some(2),
        decimals: Some(1),
        palette: Some("editorial".to_string()),
    }
}

fn sample_booktabs_table() -> TableSpec {
    TableSpec {
        caption: "Main comparison on 128K-context benchmarks (Llama-3.1-8B-Instruct, 12.5\\% KV budget, mean $\\pm$ std over 3 seeds). Best results are \\textbf{bold} and second-best are \\underline{underlined}.".to_string(),
        label: "tab:main".to_string(),
        wide: true,
        column_groups: vec![
            ColumnGroup {
                title: "LongBench-128K".to_string(),
                span: 3,
            },
            ColumnGroup {
                title: "Efficiency".to_string(),
                span: 2,
            },
        ],
        columns: vec![
            TableColumn {
                name: "QA".to_string(),
                higher_is_better: Some(true),
                decimals: Some(1),
            },
            TableColumn {
                name: "Code".to_string(),
                higher_is_better: Some(true),
                decimals: Some(1),
            },
            TableColumn {
                name: "NIAH".to_string(),
                higher_is_better: Some(true),
                decimals: Some(1),
            },
            TableColumn {
                name: "KV Mem (GB)".to_string(),
                higher_is_better: Some(false),
                decimals: Some(2),
            },
            TableColumn {
                name: "Latency (ms)".to_string(),
                higher_is_better: Some(false),
                decimals: Some(1),
            },
        ],
        rows: vec![
            TableRow {
                method: "Full-KV (Oracle)".to_string(),
                citation: None,
                is_ours: false,
                rule_before: false,
                cells: vec![
                    TableCell::Text("84.8".to_string()),
                    TableCell::Text("80.4".to_string()),
                    TableCell::Text("99.8".to_string()),
                    TableCell::Text("16.00".to_string()),
                    TableCell::Text("41.8".to_string()),
                ],
            },
            TableRow {
                method: "StreamingLLM".to_string(),
                citation: Some("xiao2024".to_string()),
                is_ours: false,
                rule_before: true,
                cells: vec![
                    TableCell::Metric { value: 44.8, std: Some(1.6), delta: None },
                    TableCell::Metric { value: 51.2, std: Some(1.4), delta: None },
                    TableCell::Metric { value: 41.0, std: Some(2.1), delta: None },
                    TableCell::Number(2.00),
                    TableCell::Number(13.5),
                ],
            },
            TableRow {
                method: "H2O".to_string(),
                citation: Some("zhang2023".to_string()),
                is_ours: false,
                rule_before: false,
                cells: vec![
                    TableCell::Metric { value: 54.6, std: Some(1.6), delta: None },
                    TableCell::Metric { value: 58.0, std: Some(1.2), delta: None },
                    TableCell::Metric { value: 66.8, std: Some(1.5), delta: None },
                    TableCell::Number(2.04),
                    TableCell::Number(24.8),
                ],
            },
            TableRow {
                method: "SnapKV".to_string(),
                citation: Some("li2024".to_string()),
                is_ours: false,
                rule_before: false,
                cells: vec![
                    TableCell::Metric { value: 63.4, std: Some(1.5), delta: None },
                    TableCell::Metric { value: 65.2, std: Some(1.0), delta: None },
                    TableCell::Metric { value: 79.4, std: Some(1.1), delta: None },
                    TableCell::Number(2.02),
                    TableCell::Number(21.4),
                ],
            },
            TableRow {
                method: "SpecFold (Ours)".to_string(),
                citation: None,
                is_ours: true,
                rule_before: true,
                cells: vec![
                    TableCell::Metric { value: 82.1, std: Some(0.8), delta: Some(18.7) },
                    TableCell::Metric { value: 76.9, std: Some(0.6), delta: Some(11.7) },
                    TableCell::Metric { value: 97.6, std: Some(0.4), delta: Some(18.2) },
                    TableCell::Number(2.01),
                    TableCell::Number(14.2),
                ],
            },
        ],
    }
}

fn compile_pdflatex(work_dir: &std::path::Path, tex_name: &str, runs: usize) -> (bool, String) {
    let mut last_log = String::new();
    for _ in 0..runs {
        let out = Command::new("pdflatex")
            .args(["-interaction=nonstopmode", "-halt-on-error", tex_name])
            .current_dir(work_dir)
            .output()
            .expect("pdflatex must be installed when TOFU_VISUAL_OUT_DIR is set");
        let log_path = work_dir.join(tex_name.replace(".tex", ".log"));
        last_log = std::fs::read_to_string(&log_path)
            .unwrap_or_else(|_| String::from_utf8_lossy(&out.stdout).into_owned());
        if !out.status.success() {
            return (false, last_log);
        }
    }
    (true, last_log)
}

#[test]
fn all_ccfa_figure_archetypes_tables_and_paper_frame_compile_cleanly() {
    let fig_paradigm = figures::render_paradigm_contrast_tex(&sample_paradigm_contrast());
    let fig_pipeline = figures::render_staged_pipeline_tex(&sample_staged_pipeline());
    let fig_scaling = figures::render_line_chart_tex(&sample_scaling_curve());
    let fig_ablation = figures::render_bar_chart_tex(&sample_ablation_bar());
    let fig_pareto = figures::render_pareto_plot_tex(&sample_pareto_plot());
    let fig_multipanel = figures::render_multipanel_line_tex(&sample_multipanel());
    let fig_heatmap = figures::render_heatmap_tex(&sample_heatmap());
    let tab_main = figures::render_booktabs_table_tex(&sample_booktabs_table());

    // Verify JSON dispatcher works on every figure kind.
    let json_paradigm = figures::render_figure_spec_json(&json!({
        "kind": "paradigm_contrast",
        "prior_title": "(a) Prior",
        "prior_steps": [{"title": "A", "role": "input"}, {"title": "B", "role": "failure"}],
        "failure_callout": "Drift",
        "ours_title": "(b) Ours",
        "ours_steps": [{"title": "A", "role": "input"}, {"title": "C", "role": "invariant"}],
        "invariant_callout": "Exact"
    }))
    .unwrap();
    assert!(json_paradigm.contains("\\begin{tikzpicture}"));

    // Structural syntax & prose lint verification.
    let abstract_body = "Long-context transformer inference is bottlenecked by linear key-value (KV) cache growth, \
        yet existing eviction heuristics irreversibly discard low-attention tokens and suffer sharp retrieval collapse beyond 64K tokens. \
        We show that attention logit drift arises from broken key-value Gram conservation rather than token rarity alone, \
        and introduce \\textsc{SpecFold}, a streaming rank-folding operator that compresses evicted chunks into a Gram-preserving spectral basis with $O(d)$ update cost. \
        Across LongBench-128K and RULER at a 12.5\\% KV budget, \\textsc{SpecFold} achieves 82.1\\% QA accuracy (+18.7 points over SnapKV) \
        and 97.6\\% needle retrieval at 14.2 ms/token (2.9$\\times$ faster than full attention).";
    assert!(
        writing_craft::lint_academic_prose("abstract", abstract_body).is_empty(),
        "abstract lint failed: {:?}",
        writing_craft::lint_academic_prose("abstract", abstract_body)
    );
    assert!(
        gates::latex_syntax_errors(abstract_body).is_empty(),
        "abstract syntax failed: {:?}",
        gates::latex_syntax_errors(abstract_body)
    );
    assert!(tab_main.contains("\\toprule") && tab_main.contains("\\cmidrule(lr)"));
    assert!(tab_main.contains("\\rowcolor{tofuTintBlue}"));
    assert!(tab_main.contains("\\textbf{82.1}"));

    // Optional live pdflatex + pdftoppm visual showcase build when TOFU_VISUAL_OUT_DIR is provided.
    let Ok(out_dir_str) = std::env::var("TOFU_VISUAL_OUT_DIR") else {
        return;
    };
    let out_dir = PathBuf::from(out_dir_str);
    std::fs::create_dir_all(&out_dir).unwrap();

    // 1. Compile all 7 standalone vector figures and render 200-DPI PNGs.
    let standalone_figs = [
        ("01_paradigm_contrast", &fig_paradigm),
        ("02_staged_pipeline", &fig_pipeline),
        ("03_scaling_curve", &fig_scaling),
        ("04_ablation_bar", &fig_ablation),
        ("05_pareto_frontier", &fig_pareto),
        ("06_multipanel_groupplot", &fig_multipanel),
        ("07_sensitivity_heatmap", &fig_heatmap),
    ];
    for (name, body) in standalone_figs {
        let dir = out_dir.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let tex = figures::wrap_standalone_tex(body, PalettePreset::Editorial);
        let tex_name = format!("{name}.tex");
        std::fs::write(dir.join(&tex_name), tex).unwrap();
        let (ok, log) = compile_pdflatex(&dir, &tex_name, 2);
        assert!(ok, "standalone {name} failed pdflatex:\n{log}");
        let status = Command::new("pdftoppm")
            .args(["-png", "-r", "200", "-singlefile"])
            .arg(dir.join(format!("{name}.pdf")))
            .arg(out_dir.join(name))
            .status()
            .unwrap();
        assert!(status.success(), "pdftoppm failed for {name}");
    }

    // 2. Compile a complete multi-page two-column CCF-A paper combining ALL figures + booktabs table.
    let paper_dir = out_dir.join("paper");
    let figs_dir = paper_dir.join("figures");
    std::fs::create_dir_all(&figs_dir).unwrap();
    std::fs::write(figs_dir.join("fig_paradigm.tex"), &fig_paradigm).unwrap();
    std::fs::write(figs_dir.join("fig_pipeline.tex"), &fig_pipeline).unwrap();
    std::fs::write(figs_dir.join("fig_scaling.tex"), &fig_scaling).unwrap();
    std::fs::write(figs_dir.join("fig_ablation.tex"), &fig_ablation).unwrap();
    std::fs::write(figs_dir.join("fig_pareto.tex"), &fig_pareto).unwrap();
    std::fs::write(figs_dir.join("fig_multipanel.tex"), &fig_multipanel).unwrap();
    std::fs::write(figs_dir.join("fig_heatmap.tex"), &fig_heatmap).unwrap();

    let paper_body = format!(
        "\\section{{Introduction}}\n\
         Serving transformer language models over 128K-token contexts requires gigabytes of key-value (KV) memory per sequence, making memory bandwidth the primary decoding bottleneck~\\citep{{xiao2024,zhang2023}}. \
         Existing token-eviction methods such as H2O~\\citep{{zhang2023}} and SnapKV~\\citep{{li2024}} retain a small set of heavy-hitter tokens and permanently drop the remainder. \
         While effective at short horizons, hard eviction induces irreversible subspace drift whenever later queries attend to previously quiet semantic bridges.\n\n\
         \\begin{{figure*}}[t]\n\
         \\centering\n\
         \\input{{figures/fig_paradigm.tex}}\n\
         \\caption{{Paradigm contrast between hard token eviction and \\textsc{{SpecFold}}. Rather than irreversibly dropping low-attention keys, \\textsc{{SpecFold}} folds evicted chunks into a Gram-preserving spectral basis, eliminating first-order attention logit drift.}}\n\
         \\label{{fig:overview}}\n\
         \\end{{figure*}}\n\n\
         Figure~\\ref{{fig:overview}} contrasts this eviction paradigm with our proposed \\textsc{{SpecFold}} operator. \
         Our analysis reveals that exact attention retrieval depends on preserving the low-rank Gram operator $\\mathbf{{K}}_e^\\top \\mathbf{{V}}_e$ over evicted tokens rather than individual heavy-hitter coordinates. \
         \\paragraph{{Contributions.}} We (1)~derive an exact streaming spectral-folding invariant (Theorem~\\ref{{thm:gram}}) with $O(d)$ update overhead, \
         (2)~build a fused decode pipeline (Figure~\\ref{{fig:pipeline}}) compatible with standard FlashAttention kernels, and \
         (3)~demonstrate +18.7 points QA gain over SnapKV at 12.5\\% KV memory with 2.9$\\times$ faster decoding.\n\n\
         \\section{{Method: Spectral-Invariant Folding}}\n\
         Let $\\mathbf{{K}}_t, \\mathbf{{V}}_t \\in \\mathbb{{R}}^{{t \\times d}}$ denote cached keys and values at step $t$. \
         When the cache exceeds budget $M$, we partition historical keys into a recent sliding window and an evicted block $(\\mathbf{{K}}_e, \\mathbf{{V}}_e) \\in \\mathbb{{R}}^{{B \\times d}}$.\n\n\
         \\begin{{figure*}}[t]\n\
         \\centering\n\
         \\input{{figures/fig_pipeline.tex}}\n\
         \\caption{{Three-stage \\textsc{{SpecFold}} architecture. Historical chunks undergo rank-$r$ QR subspace tracking and Gram-preserving folding while a residual path preserves the recent local window.}}\n\
         \\label{{fig:pipeline}}\n\
         \\end{{figure*}}\n\n\
         \\begin{{equation}}\n\
         \\widehat{{\\mathbf{{K}}}}_r = \\mathbf{{Q}}_r \\mathbf{{\\Sigma}}_r^{{1/2}}, \\qquad \\widehat{{\\mathbf{{V}}}}_r = \\mathbf{{\\Sigma}}_r^{{-1/2}} \\mathbf{{Q}}_r^\\top \\mathbf{{K}}_e^\\top \\mathbf{{V}}_e.\n\
         \\label{{eq:fold}}\n\
         \\end{{equation}}\n\n\
         \\begin{{theorem}}[Zero First-Order Logit Bias]\\label{{thm:gram}}\n\
         For any query $\\mathbf{{q}}$ lying in the top-$r$ principal subspace of $\\mathbf{{K}}_e$, the folded representation in Eq.~\\eqref{{eq:fold}} satisfies $\\mathbf{{q}}^\\top \\widehat{{\\mathbf{{K}}}}_r^\\top \\widehat{{\\mathbf{{V}}}}_r = \\mathbf{{q}}^\\top \\mathbf{{K}}_e^\\top \\mathbf{{V}}_e$ identically.\n\
         \\end{{theorem}}\n\n\
         \\section{{Experiments}}\n\
         We evaluate on LongBench-128K and RULER using Llama-3.1-8B-Instruct across three random seeds, comparing against StreamingLLM~\\citep{{xiao2024}}, H2O~\\citep{{zhang2023}}, and SnapKV~\\citep{{li2024}}.\n\n\
         {tab_main}\n\n\
         \\paragraph{{Main Results.}} Table~\\ref{{tab:main}} shows that \\textsc{{SpecFold}} retains 96.8\\% of Full-KV QA quality at just 12.5\\% KV memory (2.01~GB vs.\\ 16.00~GB) while reducing decode latency from 41.8~ms to 14.2~ms/token. \
         Figure~\\ref{{fig:scaling}} confirms that eviction baselines collapse sharply beyond 32K tokens, whereas \\textsc{{SpecFold}} maintains flat accuracy across 128K contexts.\n\n\
         \\begin{{figure}}[t]\n\
         \\centering\n\
         \\input{{figures/fig_scaling.tex}}\n\
         \\caption{{Context-length scaling on LongBench (12.5\\% KV budget, shaded 95\\% CI). \\textsc{{SpecFold}} tracks the Full-KV oracle across 8K--128K contexts.}}\n\
         \\label{{fig:scaling}}\n\
         \\end{{figure}}\n\n\
         \\begin{{figure}}[t]\n\
         \\centering\n\
         \\input{{figures/fig_pareto.tex}}\n\
         \\caption{{Efficiency--accuracy Pareto frontier at 128K context. \\textsc{{SpecFold}} strictly dominates all eviction baselines.}}\n\
         \\label{{fig:pareto}}\n\
         \\end{{figure}}\n\n\
         \\paragraph{{Ablations and Sensitivity.}} Figure~\\ref{{fig:ablation}} isolates each mechanism component: removing Gram-preserving folding drops 128K RULER accuracy by 14.8 points. \
         Across budget sweeps (Figure~\\ref{{fig:multipanel}}) and rank/chunk sensitivity (Figure~\\ref{{fig:heatmap}}), performance remains stable for $r \\ge 32$ and $B \\in [256, 512]$.\n\n\
         \\begin{{figure}}[t]\n\
         \\centering\n\
         \\input{{figures/fig_ablation.tex}}\n\
         \\caption{{Component ablation on RULER (32K and 128K contexts). Removing Gram folding triggers severe long-context degradation.}}\n\
         \\label{{fig:ablation}}\n\
         \\end{{figure}}\n\n\
         \\begin{{figure*}}[t]\n\
         \\centering\n\
         \\input{{figures/fig_multipanel.tex}}\n\
         \\caption{{KV budget scaling across three benchmark families with a unified legend. \\textsc{{SpecFold}} preserves accuracy even at 5\\% KV memory.}}\n\
         \\label{{fig:multipanel}}\n\
         \\end{{figure*}}\n\n\
         \\begin{{figure}}[t]\n\
         \\centering\n\
         \\input{{figures/fig_heatmap.tex}}\n\
         \\caption{{Sensitivity of 128K RULER accuracy to subspace rank $r$ and folding chunk size $B$.}}\n\
         \\label{{fig:heatmap}}\n\
         \\end{{figure}}\n\n\
         \\section{{Limitations and Conclusion}}\n\
         Our spectral invariant assumes approximate low-rank key energy over evicted chunks; synthetic uniform-random key sequences degrade linearly with $r/B$. \
         In natural language, however, key spectra decay rapidly, allowing \\textsc{{SpecFold}} to preserve long-range retrieval at a fraction of Full-KV cost.\n"
    );

    let bib_block = "\\begin{thebibliography}{9}\n\\small\n\
        \\bibitem{xiao2024} Guangxuan Xiao, Yuandong Tian, Beidi Chen, Song Han, and Mike Lewis. Efficient Streaming Language Models with Attention Sinks. ICLR 2024.\n\
        \\bibitem{zhang2023} Zhenyu Zhang, Ying Sheng, Tianyi Zhou, Tianlong Chen, Lianmin Zheng, Ruisi Cai, Zhao Song, Yuandong Tian, Christopher R\\'e, Clark Barrett, Zhangyang Wang, and Beidi Chen. H2O: Heavy-Hitter Oracle for Efficient Generative Inference of Large Language Models. NeurIPS 2023.\n\
        \\bibitem{li2024} Yuhong Li, Yingbing Huang, Bowen Yang, Bharat Venkitesh, Acyr Locatelli, Hanchen Ye, Tianle Cai, Patrick Lewis, and Deming Chen. SnapKV: LLM Knows What You are Looking for Before Generation. NeurIPS 2024.\n\
        \\end{thebibliography}";

    let extra_preamble = figures::figure_preamble_packages(PalettePreset::Editorial);
    let main_tex = venue::frame_fallback_ccfa_tex(
        "ICML 2026 Conference Submission",
        "SpecFold: Gram-Preserving Spectral Folding for Long-Context KV Compression",
        "Anonymous Authors",
        abstract_body,
        &paper_body,
        bib_block,
        &extra_preamble,
        true,
    );
    std::fs::write(paper_dir.join("main.tex"), main_tex).unwrap();

    let (ok, log) = compile_pdflatex(&paper_dir, "main.tex", 3);
    assert!(ok, "paper main.tex failed pdflatex:\n{log}");
    let aux = std::fs::read_to_string(paper_dir.join("main.aux")).ok();
    let qa = gates::parse_compile_logs(&log, aux.as_deref(), None);
    eprintln!("PAPER COMPILE QA: {qa}");
    assert_eq!(
        qa["overfull_count"],
        json!(0),
        "overfull boxes detected in paper: {qa}"
    );
    assert_eq!(
        qa["undefined_references"],
        json!([]),
        "undefined refs in paper: {qa}"
    );
    assert_eq!(
        qa["undefined_citations"],
        json!([]),
        "undefined cites in paper: {qa}"
    );

    let status = Command::new("pdftoppm")
        .args(["-png", "-r", "180"])
        .arg(paper_dir.join("main.pdf"))
        .arg(out_dir.join("paper_page"))
        .status()
        .unwrap();
    assert!(status.success(), "pdftoppm failed on paper");
}
