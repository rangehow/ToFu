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
    self, AlgorithmSpec, AlgorithmStep, ArchitectureBranch, ArchitectureFlowSpec, BarChartSpec,
    BarDatum, BarSeries, ColumnGroup, CompositeFigureSpec, CompositePanelSpec, DiagramBlock,
    HeatmapSpec, LineAnnotation, LineChartSpec, LinePoint, LineSeries, MultiPanelSpec,
    PalettePreset, ParadigmContrastSpec, ParetoPlotSpec, ParetoPoint, PipelineStage,
    QualitativeCaseSpec, RadarChartSpec, RadarSeries, StackedBarSpec, StackedComponent,
    StagedPipelineSpec, TableCell, TableColumn, TableRow, TableSpec, TakeawayBoxSpec,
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
                subtitle: Some("$\\mathcal{O}(d)$ streaming basis".to_string()),
                role: Some("novel".to_string()),
            },
            DiagramBlock {
                title: "Exact Rank Folding".to_string(),
                subtitle: Some("Preserves $\\mathbf{K}_e^\\top \\mathbf{V}_e$".to_string()),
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
        compact: false,
        suppress_sublabels: false,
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
                        title: "Mass Anchor".to_string(),
                        subtitle: Some("Exact softmax mass".to_string()),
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
                        subtitle: Some("$2.9\\times$ throughput".to_string()),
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
        vertical_marker: Some(("64K cliff".to_string(), 64.0)),
        annotations: vec![LineAnnotation {
            x: 128.0,
            y: 82.1,
            text: "+18.7 pts".to_string(),
            anchor: Some("north".to_string()),
        }],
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
        horizontal: false,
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
            vertical_marker: None,
            annotations: Vec::new(),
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
        panel_width_cm: None,
        panel_height_cm: None,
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
        show_colorbar: true,
        higher_is_better: Some(true),
        palette: Some("editorial".to_string()),
    }
}

fn sample_architecture_flow() -> ArchitectureFlowSpec {
    ArchitectureFlowSpec {
        input: DiagramBlock {
            title: "Token Stream $\\mathbf{X}_t$".to_string(),
            subtitle: Some("$\\mathbb{R}^{L \\times d}$".to_string()),
            role: Some("input".to_string()),
        },
        branches: vec![
            ArchitectureBranch {
                name: "Branch 1: Spectral Fold".to_string(),
                blocks: vec![
                    DiagramBlock {
                        title: "Subspace Sketch".to_string(),
                        subtitle: Some("Rank-$r$ QR".to_string()),
                        role: Some("novel".to_string()),
                    },
                    DiagramBlock {
                        title: "Gram Folding".to_string(),
                        subtitle: Some("$\\mathbf{K}_e^\\top \\mathbf{V}_e$".to_string()),
                        role: Some("invariant".to_string()),
                    },
                ],
                edge_label: Some("global".to_string()),
            },
            ArchitectureBranch {
                name: "Branch 2: Recent Window".to_string(),
                blocks: vec![
                    DiagramBlock {
                        title: "Sliding Cache".to_string(),
                        subtitle: Some("Last $W$ tokens".to_string()),
                        role: Some("frozen".to_string()),
                    },
                    DiagramBlock {
                        title: "Exact Local Attn".to_string(),
                        subtitle: Some("Zero approximation".to_string()),
                        role: Some("frozen".to_string()),
                    },
                ],
                edge_label: Some("local".to_string()),
            },
            ArchitectureBranch {
                name: "Branch 3: Sink Anchors".to_string(),
                blocks: vec![DiagramBlock {
                    title: "Attention Sinks".to_string(),
                    subtitle: Some("First $S=4$".to_string()),
                    role: Some("frozen".to_string()),
                }],
                edge_label: Some("sink".to_string()),
            },
        ],
        fusion_op: Some("$\\oplus$".to_string()),
        fusion_label: Some("Exact Merge".to_string()),
        post_blocks: vec![DiagramBlock {
            title: "Fused Flash Decode".to_string(),
            subtitle: Some("$2.9\\times$ speed".to_string()),
            role: Some("novel".to_string()),
        }],
        output: DiagramBlock {
            title: "Next Logits".to_string(),
            subtitle: Some("Bounded error".to_string()),
            role: Some("output".to_string()),
        },
        residual_label: Some("Query broadcast $\\mathbf{q}_t$".to_string()),
        show_legend: true,
        palette: Some("editorial".to_string()),
    }
}

fn sample_stacked_bar() -> StackedBarSpec {
    StackedBarSpec {
        categories: vec![
            "Full-KV".to_string(),
            "H2O".to_string(),
            "SnapKV".to_string(),
            "SpecFold (Ours)".to_string(),
        ],
        ylabel: "Decode Latency (ms / tok)".to_string(),
        title: None,
        components: vec![
            StackedComponent {
                name: "KV HBM Load".to_string(),
                values: vec![24.0, 12.1, 9.2, 4.1],
            },
            StackedComponent {
                name: "Attention Kernel".to_string(),
                values: vec![11.5, 6.9, 6.4, 4.3],
            },
            StackedComponent {
                name: "FFN & Proj".to_string(),
                values: vec![6.3, 5.8, 5.8, 5.8],
            },
        ],
        show_totals: true,
        horizontal: false,
        width_cm: None,
        height_cm: None,
        palette: Some("editorial".to_string()),
    }
}

fn sample_radar_chart() -> RadarChartSpec {
    RadarChartSpec {
        axes: vec![
            "QA".to_string(),
            "Code".to_string(),
            "NIAH".to_string(),
            "Multi-Hop".to_string(),
            "Throughput".to_string(),
            "Mem Eff.".to_string(),
        ],
        series: vec![
            RadarSeries {
                name: "SpecFold (Ours)".to_string(),
                values: vec![82.1, 76.9, 97.6, 84.5, 91.0, 88.0],
                is_ours: true,
            },
            RadarSeries {
                name: "SnapKV".to_string(),
                values: vec![63.4, 65.2, 79.4, 61.0, 62.0, 87.0],
                is_ours: false,
            },
            RadarSeries {
                name: "H2O".to_string(),
                values: vec![54.6, 58.0, 66.8, 52.0, 54.0, 86.0],
                is_ours: false,
            },
        ],
        min_val: Some(0.0),
        max_val: Some(100.0),
        radius_cm: None,
        palette: Some("editorial".to_string()),
    }
}

fn sample_qualitative_case() -> QualitativeCaseSpec {
    QualitativeCaseSpec {
        prompt_header: "128K Multi-Hop Retrieval Query (Document Span #41,200)".to_string(),
        prompt_body: "Which treaty annex set the 1894 harbor tariff exemption referenced in Appendix C?".to_string(),
        baseline_title: "(a) SnapKV (12.5% KV Hard Eviction)".to_string(),
        baseline_body: "Evicted low-attention bridge clause at token 41K during prompt prefill; confused Annex IV with the 1888 customs schedule and fabricated a 12% duty rate.".to_string(),
        baseline_verdict: "Incorrect -- bridge key irreversibly dropped at step 41K".to_string(),
        ours_title: "(b) SpecFold (Ours, 12.5% Spectral-Folded KV)".to_string(),
        ours_body: "Retained principal key-value Gram operator $\\mathbf{K}_e^\\top \\mathbf{V}_e$ over chunk 41K; retrieved Annex IX-b verbatim with exact 0% coastal transit exemption.".to_string(),
        ours_verdict: "Exact match -- zero bridge-key retrieval cliff".to_string(),
        width_cm: None,
        palette: Some("editorial".to_string()),
    }
}

fn sample_composite_teaser() -> CompositeFigureSpec {
    let mut left_val = serde_json::to_value(sample_paradigm_contrast()).unwrap();
    left_val["kind"] = json!("paradigm_contrast");
    let mut right_val = serde_json::to_value(sample_scaling_curve()).unwrap();
    right_val["kind"] = json!("line");
    CompositeFigureSpec {
        panels: vec![
            CompositePanelSpec {
                subcaption: "Hard eviction drops quiet bridge keys; SpecFold preserves $\\mathbf{K}_e^\\top \\mathbf{V}_e$.".to_string(),
                spec: left_val,
                width_fraction: Some(0.54),
            },
            CompositePanelSpec {
                subcaption: "LongBench-128K accuracy vs. context length (12.5% KV budget).".to_string(),
                spec: right_val,
                width_fraction: Some(0.42),
            },
        ],
    }
}

fn sample_algorithm() -> AlgorithmSpec {
    AlgorithmSpec {
        title: "Streaming Spectral-Invariant KV Folding (SpecFold)".to_string(),
        label: "alg:specfold".to_string(),
        inputs: vec![
            "Incoming key-value stream $(\\mathbf{K}_t, \\mathbf{V}_t)$".to_string(),
            "Rank $r$, chunk size $B$, window $W$".to_string(),
        ],
        outputs: vec!["Folded cache $(\\widehat{\\mathbf{K}}_r, \\widehat{\\mathbf{V}}_r)$".to_string()],
        steps: vec![
            AlgorithmStep {
                kind: "for".to_string(),
                text: "each evicted chunk $(\\mathbf{K}_e, \\mathbf{V}_e) \\in \\mathbb{R}^{B \\times d}$".to_string(),
                comment: Some("$\\mathcal{O}(B d r)$".to_string()),
            },
            AlgorithmStep {
                kind: "stmt".to_string(),
                text: "Update rank-$r$ orthogonal basis $\\mathbf{Q}_r$ via streaming QR".to_string(),
                comment: None,
            },
            AlgorithmStep {
                kind: "stmt".to_string(),
                text: "Compute $\\widehat{\\mathbf{K}}_r = \\mathbf{Q}_r \\mathbf{\\Sigma}_r^{1/2}$ and $\\widehat{\\mathbf{V}}_r = \\mathbf{\\Sigma}_r^{-1/2} \\mathbf{Q}_r^\\top \\mathbf{K}_e^\\top \\mathbf{V}_e$".to_string(),
                comment: Some("Eq. (1)".to_string()),
            },
            AlgorithmStep {
                kind: "endfor".to_string(),
                text: String::new(),
                comment: None,
            },
            AlgorithmStep {
                kind: "return".to_string(),
                text: "Concatenate sink anchors, $(\\widehat{\\mathbf{K}}_r, \\widehat{\\mathbf{V}}_r)$, and recent window $W$".to_string(),
                comment: None,
            },
        ],
        complexity: Some("$\\mathcal{O}(d r)$ per token, zero extra attention passes".to_string()),
        wide: false,
    }
}

fn sample_takeaway_box() -> TakeawayBoxSpec {
    TakeawayBoxSpec {
        title: "Key Insight".to_string(),
        body: "Long-context retrieval collapse stems from breaking Gram conservation $\\mathbf{K}_e^\\top \\mathbf{V}_e$ rather than low local attention scores; by Theorem~\\ref{thm:gram}, \\textsc{SpecFold} preserves 96.8% of Full-KV accuracy at 12.5% memory.".to_string(),
        tone: Some("insight".to_string()),
    }
}

fn sample_booktabs_table() -> TableSpec {
    TableSpec {
        caption: "Main comparison on 128K-context benchmarks (Llama-3.1-8B-Instruct, 12.5\\% KV budget, mean $\\pm$ std over 3 seeds). Best results are \\textbf{bold} and second-best are \\underline{underlined}.".to_string(),
        label: "tab:main".to_string(),
        wide: true,
        caption_below: false,
        footnote: None,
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
                is_oracle: true,
                rule_before: false,
                group_header: None,
                cells: vec![
                    TableCell::Number(84.8),
                    TableCell::Number(80.4),
                    TableCell::Number(99.8),
                    TableCell::Number(16.00),
                    TableCell::Number(41.8),
                ],
            },
            TableRow {
                method: "StreamingLLM".to_string(),
                citation: Some("xiao2024".to_string()),
                is_ours: false,
                is_oracle: false,
                rule_before: true,
                group_header: Some("12.5% KV Cache Compression Baselines".to_string()),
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
                is_oracle: false,
                rule_before: false,
                group_header: None,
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
                is_oracle: false,
                rule_before: false,
                group_header: None,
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
                is_oracle: false,
                rule_before: true,
                group_header: None,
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
    let fig_arch = figures::render_architecture_flow_tex(&sample_architecture_flow());
    let fig_stacked = figures::render_stacked_bar_tex(&sample_stacked_bar());
    let fig_radar = figures::render_radar_chart_tex(&sample_radar_chart());
    let fig_case = figures::render_qualitative_case_tex(&sample_qualitative_case());
    assert!(
        fig_case.contains(r"\ifdim\linewidth<"),
        "case must reflow to the actual column"
    );
    assert!(
        fig_case.contains("qbase.south west"),
        "stack the second answer under the first"
    );
    let fig_composite = figures::render_composite_tex(&sample_composite_teaser()).unwrap();
    let algo_main = figures::render_algorithm_tex(&sample_algorithm());
    let takeaway_box = figures::render_takeaway_box_tex(&sample_takeaway_box());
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

    // 1. Compile all 12 standalone vector figures + Nature 2x2 multipanel + ACL palette curve
    //    + standalone booktabs table + algorithm/takeaway box and render 200-DPI PNGs.
    let fig_mp_2x2 = figures::render_multipanel_line_tex(&MultiPanelSpec {
        panels: vec![
            sample_multipanel().panels[0].clone(),
            sample_multipanel().panels[1].clone(),
            sample_multipanel().panels[2].clone(),
            LineChartSpec {
                xlabel: "KV Budget (%)".to_string(),
                ylabel: "Summ. ROUGE-L".to_string(),
                title: Some("Long Summarization".to_string()),
                log_x: false,
                reference_line: Some(("Full-KV".to_string(), 34.2)),
                vertical_marker: None,
                annotations: Vec::new(),
                width_cm: None,
                height_cm: None,
                palette: Some("nature".to_string()),
                series: vec![
                    LineSeries {
                        name: "SpecFold (Ours)".to_string(),
                        is_ours: true,
                        dashed: false,
                        points: [5.0, 12.5, 25.0, 50.0]
                            .into_iter()
                            .zip([31.4, 33.1, 33.8, 34.0])
                            .map(|(x, y)| LinePoint {
                                x,
                                y,
                                err: Some(0.4),
                            })
                            .collect(),
                    },
                    LineSeries {
                        name: "SnapKV".to_string(),
                        is_ours: false,
                        dashed: false,
                        points: [5.0, 12.5, 25.0, 50.0]
                            .into_iter()
                            .zip([24.2, 27.6, 30.1, 32.0])
                            .map(|(x, y)| LinePoint {
                                x,
                                y,
                                err: Some(0.6),
                            })
                            .collect(),
                    },
                    LineSeries {
                        name: "H2O".to_string(),
                        is_ours: false,
                        dashed: true,
                        points: [5.0, 12.5, 25.0, 50.0]
                            .into_iter()
                            .zip([21.8, 25.1, 28.0, 30.8])
                            .map(|(x, y)| LinePoint {
                                x,
                                y,
                                err: Some(0.7),
                            })
                            .collect(),
                    },
                ],
            },
        ],
        palette: Some("nature".to_string()),
        panel_width_cm: None,
        panel_height_cm: None,
    });
    let mut acl_scaling_spec = sample_scaling_curve();
    acl_scaling_spec.palette = Some("acl".to_string());
    let fig_acl_scaling = figures::render_line_chart_tex(&acl_scaling_spec);

    let standalone_figs: Vec<(&str, &str, PalettePreset)> = vec![
        (
            "01_paradigm_contrast",
            &fig_paradigm,
            PalettePreset::Editorial,
        ),
        (
            "02_staged_pipeline",
            &fig_pipeline,
            PalettePreset::Editorial,
        ),
        ("03_scaling_curve", &fig_scaling, PalettePreset::Editorial),
        ("04_ablation_bar", &fig_ablation, PalettePreset::Editorial),
        ("05_pareto_frontier", &fig_pareto, PalettePreset::Editorial),
        (
            "06_multipanel_groupplot",
            &fig_multipanel,
            PalettePreset::Editorial,
        ),
        (
            "07_sensitivity_heatmap",
            &fig_heatmap,
            PalettePreset::Editorial,
        ),
        ("08_architecture_flow", &fig_arch, PalettePreset::Editorial),
        (
            "09_stacked_latency_bar",
            &fig_stacked,
            PalettePreset::Editorial,
        ),
        ("10_radar_profile", &fig_radar, PalettePreset::Editorial),
        ("11_qualitative_case", &fig_case, PalettePreset::Editorial),
        (
            "12_composite_teaser",
            &fig_composite,
            PalettePreset::Editorial,
        ),
        (
            "13_multipanel_2x2_nature",
            &fig_mp_2x2,
            PalettePreset::Nature,
        ),
        (
            "14_scaling_acl_palette",
            &fig_acl_scaling,
            PalettePreset::Acl,
        ),
    ];
    for (name, body, pal) in standalone_figs {
        let dir = out_dir.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let tex = figures::wrap_standalone_tex(body, pal);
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
    std::fs::write(figs_dir.join("fig_arch.tex"), &fig_arch).unwrap();
    std::fs::write(figs_dir.join("fig_stacked.tex"), &fig_stacked).unwrap();
    std::fs::write(figs_dir.join("fig_radar.tex"), &fig_radar).unwrap();
    std::fs::write(figs_dir.join("fig_case.tex"), &fig_case).unwrap();
    std::fs::write(figs_dir.join("fig_composite.tex"), &fig_composite).unwrap();

    let paper_body = format!(
        "\\section{{Introduction}}\n\
         Serving transformer language models over 128K-token contexts requires gigabytes of key-value (KV) memory per sequence, making memory bandwidth the primary decoding bottleneck~\\citep{{xiao2024,zhang2023}}. \
         Existing token-eviction methods such as H2O~\\citep{{zhang2023}} and SnapKV~\\citep{{li2024}} retain a small set of heavy-hitter tokens and permanently drop the remainder. \
         While effective at short horizons, hard eviction induces irreversible subspace drift whenever later queries attend to previously quiet semantic bridges.\n\n\
          \\begin{{figure*}}[t]\n\
          \\centering\n\
          \\begin{{adjustbox}}{{max width=\\linewidth}}\n\
          \\input{{figures/fig_composite.tex}}\n\
          \\end{{adjustbox}}\n\
          \\caption{{Overview of \\textsc{{SpecFold}}. (a)~Hard eviction breaks Gram conservation on low-attention bridge keys, whereas \\textsc{{SpecFold}} folds evicted chunks into a rank-$r$ spectral basis. (b)~On LongBench-128K at 12.5\\% KV memory, \\textsc{{SpecFold}} tracks Full-KV closely (+18.7 points over SnapKV at 128K).}}\n\
          \\label{{fig:overview}}\n\
          \\end{{figure*}}\n\n\
          {takeaway_box}\n\n\
          Figure~\\ref{{fig:overview}} contrasts this eviction paradigm with our proposed \\textsc{{SpecFold}} operator. \
          Our analysis reveals that exact attention retrieval depends on preserving the low-rank Gram operator $\\mathbf{{K}}_e^\\top \\mathbf{{V}}_e$ over evicted tokens rather than individual heavy-hitter coordinates. \
          \\paragraph{{Contributions.}} We (1)~derive an exact streaming spectral-folding invariant (Theorem~\\ref{{thm:gram}}, Algorithm~\\ref{{alg:specfold}}) with $\\mathcal{{O}}(d r)$ update overhead, \
          (2)~build a multi-branch fused decode architecture (Figure~\\ref{{fig:pipeline}}) compatible with standard FlashAttention kernels, and \
          (3)~demonstrate +18.7 points QA gain over SnapKV at 12.5\\% KV memory with $2.9\\times$ faster decoding.\n\n\
          \\section{{Method: Spectral-Invariant Folding}}\n\
          Let $\\mathbf{{K}}_t, \\mathbf{{V}}_t \\in \\mathbb{{R}}^{{t \\times d}}$ denote cached keys and values at step $t$. \
          When the cache exceeds budget $M$, we partition historical keys into a recent sliding window and an evicted block $(\\mathbf{{K}}_e, \\mathbf{{V}}_e) \\in \\mathbb{{R}}^{{B \\times d}}$.\n\n\
          \\begin{{figure*}}[t]\n\
          \\centering\n\
          \\begin{{adjustbox}}{{max width=\\linewidth}}\n\
          \\input{{figures/fig_arch.tex}}\n\
          \\end{{adjustbox}}\n\
          \\caption{{Multi-branch \\textsc{{SpecFold}} architecture. Historical chunks undergo rank-$r$ spectral folding in parallel with the exact recent sliding window and attention sinks before fused Flash decoding.}}\n\
          \\label{{fig:pipeline}}\n\
          \\end{{figure*}}\n\n\
          {algo_main}\n\n\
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
          \\begin{{adjustbox}}{{max width=\\linewidth}}\n\
          \\input{{figures/fig_heatmap.tex}}\n\
          \\end{{adjustbox}}\n\
          \\caption{{Sensitivity of 128K RULER accuracy to subspace rank $r$ and folding chunk size $B$.}}\n\
          \\label{{fig:heatmap}}\n\
          \\end{{figure}}\n\n\
          \\paragraph{{Latency Breakdown, Capability Profile, and Qualitative Analysis.}} Figure~\\ref{{fig:stacked}} decomposes decoding latency into KV HBM load, attention kernel, and FFN compute: \\textsc{{SpecFold}} reduces KV HBM load by 5.8$\\times$ relative to Full-KV. Figure~\\ref{{fig:radar}} summarizes our multi-axis capability profile, and Figure~\\ref{{fig:case}} illustrates a 128K multi-hop retrieval trace where SnapKV evicts the critical bridge clause while \\textsc{{SpecFold}} retrieves it verbatim.\n\n\
          \\begin{{figure}}[t]\n\
          \\centering\n\
          \\begin{{adjustbox}}{{max width=\\linewidth}}\n\
          \\input{{figures/fig_case.tex}}\n\
          \\end{{adjustbox}}\n\
          \\caption{{Qualitative 128K multi-hop error analysis. Hard eviction discards the quiet bridge clause at token 41K, whereas \\textsc{{SpecFold}} preserves its Gram subspace and retrieves Annex IX-b verbatim.}}\n\
          \\label{{fig:case}}\n\
          \\end{{figure}}\n\n\
          \\begin{{figure}}[t]\n\
          \\centering\n\
          \\begin{{adjustbox}}{{max width=\\linewidth}}\n\
          \\input{{figures/fig_stacked.tex}}\n\
          \\end{{adjustbox}}\n\
          \\caption{{Per-token decode latency breakdown at 128K context. KV HBM transfer drops from 24.0~ms to 4.1~ms.}}\n\
          \\label{{fig:stacked}}\n\
          \\end{{figure}}\n\n\
          \\begin{{figure}}[t]\n\
          \\centering\n\
          \\begin{{adjustbox}}{{max width=\\linewidth}}\n\
          \\input{{figures/fig_radar.tex}}\n\
          \\end{{adjustbox}}\n\
          \\caption{{Normalized six-axis capability profile across QA, Code, NIAH, Multi-Hop, Throughput, and Memory Efficiency.}}\n\
          \\label{{fig:radar}}\n\
          \\end{{figure}}\n\n\
         \\section{{Conclusion}}\n\
         We introduced \\textsc{{SpecFold}}, a streaming spectral-folding operator that preserves the evicted key-value Gram matrix $\\mathbf{{K}}_e^\\top \\mathbf{{V}}_e$ with $\\mathcal{{O}}(d r)$ per-token cost. \
         Across LongBench-128K and RULER at a 12.5\\% KV memory budget, \\textsc{{SpecFold}} eliminates the 64K retrieval cliff (+18.7 points QA over SnapKV) while achieving $2.9\\times$ faster decoding than Full-KV attention.\n\n\
         \\section*{{Limitations}}\n\
         Our spectral invariant assumes approximate low-rank key energy over evicted chunks; synthetic uniform-random key sequences with flat singular spectra degrade linearly with $r/B$. \
         In addition, our evaluations cover English long-context benchmarks on 8B-parameter models and have not yet been verified on multilingual 70B deployments.\n\n\
         \\section*{{Ethics Statement}}\n\
         All experiments rely solely on publicly released academic benchmarks (LongBench and RULER) and open-weights models without human-subject data collection or personally identifiable information. \
         Reducing KV memory footprint lowers inference energy consumption for long-context language models.\n"
    );

    let bib_block = "\\begin{thebibliography}{9}\n\\small\n\
        \\bibitem{xiao2024} Guangxuan Xiao, Yuandong Tian, Beidi Chen, Song Han, and Mike Lewis. Efficient Streaming Language Models with Attention Sinks. ICLR 2024.\n\
        \\bibitem{zhang2023} Zhenyu Zhang, Ying Sheng, Tianyi Zhou, Tianlong Chen, Lianmin Zheng, Ruisi Cai, Zhao Song, Yuandong Tian, Christopher R\\'e, Clark Barrett, Zhangyang Wang, and Beidi Chen. H2O: Heavy-Hitter Oracle for Efficient Generative Inference of Large Language Models. NeurIPS 2023.\n\
        \\bibitem{li2024} Yuhong Li, Yingbing Huang, Bowen Yang, Bharat Venkitesh, Acyr Locatelli, Hanchen Ye, Tianle Cai, Patrick Lewis, and Deming Chen. SnapKV: LLM Knows What You are Looking for Before Generation. NeurIPS 2024.\n\
        \\end{thebibliography}";

    let extra_preamble = figures::figure_preamble_packages(PalettePreset::Acl);
    let main_tex = venue::frame_fallback_ccfa_tex(
        "ACL 2027 Conference Submission",
        "SpecFold: Gram-Preserving Spectral Folding for Long-Context KV Compression",
        "Anonymous Authors",
        abstract_body,
        &paper_body,
        bib_block,
        &extra_preamble,
        true,
    );
    std::fs::write(paper_dir.join("main.tex"), &main_tex).unwrap();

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
    let body_pages = qa["body_pages"].as_u64().unwrap_or(0);
    assert!(
        (2..=8).contains(&body_pages),
        "ACL body_pages must be in 2..=8 (excluding Limitations/Ethics/Refs), got: {qa}"
    );
    let catalogue = venue::shipped_catalogue();
    let conformance = venue::audit_venue_conformance(
        "ACL 2027",
        "submission",
        Some("long"),
        &main_tex,
        &[("body".to_string(), paper_body.clone())],
        Some(&qa),
        None,
        &catalogue,
    );
    eprintln!("ACL VENUE CONFORMANCE: {conformance}");
    assert_eq!(
        conformance["passed"],
        json!(true),
        "ACL 2027 showcase paper must pass venue conformance gate: {conformance}"
    );

    let status = Command::new("pdftoppm")
        .args(["-png", "-r", "180"])
        .arg(paper_dir.join("main.pdf"))
        .arg(out_dir.join("paper_page"))
        .status()
        .unwrap();
    assert!(status.success(), "pdftoppm failed on paper");
}
