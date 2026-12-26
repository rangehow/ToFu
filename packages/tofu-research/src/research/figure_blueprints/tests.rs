use super::*;

#[test]
fn blueprint_compiles_all_four_categories_without_ai_slop() {
    let spec = FigureBlueprintSpec {
        width_mm: 165.0,
        height_mm: 68.0,
        theme: AcademicTheme::Editorial,
        layout: "row".into(),
        panel_dividers: true,
        panels: vec![
            BlueprintPanel {
                tag: "(a)".into(),
                title: "Zipf Posting-List Pruning".into(),
                width_weight: 1.05,
                content: PanelContent::TokenMaskGrid {
                    query_label: Some("Query: \"Which liner sank in 1912?\"".into()),
                    tokens: vec![
                        TokenScoreCell {
                            token: "which".into(),
                            metric_label: "df 318k".into(),
                            magnitude: 0.96,
                            state: "prune".into(),
                        },
                        TokenScoreCell {
                            token: "liner".into(),
                            metric_label: "df 14k".into(),
                            magnitude: 0.24,
                            state: "keep".into(),
                        },
                        TokenScoreCell {
                            token: "1912".into(),
                            metric_label: "df 18k".into(),
                            magnitude: 0.30,
                            state: "anchor".into(),
                        },
                    ],
                    threshold_label: Some("D_max(N)".into()),
                    threshold_fraction: Some(0.45),
                    mask_title: None,
                    mask_rows: Vec::new(),
                    mask_legend: Vec::new(),
                    memory_title: Some("96.4 B/doc RAM Record".into()),
                    memory_segments: vec![
                        MemoryStripSegment {
                            label: "ID".into(),
                            size_label: "8B".into(),
                            bytes: 8.0,
                            tone: "muted".into(),
                        },
                        MemoryStripSegment {
                            label: "Pruned Keys".into(),
                            size_label: "56B".into(),
                            bytes: 56.0,
                            tone: "primary".into(),
                        },
                        MemoryStripSegment {
                            label: "Dict".into(),
                            size_label: "24B".into(),
                            bytes: 24.0,
                            tone: "secondary".into(),
                        },
                        MemoryStripSegment {
                            label: "CRC".into(),
                            size_label: "8B".into(),
                            bytes: 8.0,
                            tone: "muted".into(),
                        },
                    ],
                    equation_latex: Some(
                        r"D_{\max}(N)=\min(\alpha_0 N,\,C_0 N^{\gamma})".into(),
                    ),
                },
            },
            BlueprintPanel {
                tag: "(b)".into(),
                title: "Dual-Track Routing and Claim Gate".into(),
                width_weight: 1.15,
                content: PanelContent::ArchitectureSchematic {
                    horizontal: false,
                    stages: vec![
                        ArchStage {
                            group_label: Some("Sub-Kilobyte RAM Index".into()),
                            edge_from_prev: None,
                            nodes: vec![
                                ArchNode {
                                    title: "Lexical CCK-Scale".into(),
                                    subtitle: Some("Zipf-bounded keys".into()),
                                    shape: "block".into(),
                                    role: "novel".into(),
                                },
                                ArchNode {
                                    title: "Neural mGTE-Cal".into(),
                                    subtitle: Some("Zero-retrain transfer".into()),
                                    shape: "block".into(),
                                    role: "secondary".into(),
                                },
                            ],
                        },
                        ArchStage {
                            group_label: None,
                            edge_from_prev: Some("top-1 doc id".into()),
                            nodes: vec![ArchNode {
                                title: "Cold-Store Fetch + Reader".into(),
                                subtitle: Some("Full text loaded on demand".into()),
                                shape: "storage".into(),
                                role: "neutral".into(),
                            }],
                        },
                        ArchStage {
                            group_label: None,
                            edge_from_prev: Some("claim check".into()),
                            nodes: vec![ArchNode {
                                title: "Log-Odds Gate".into(),
                                subtitle: Some(
                                    "{{MATH:\\log(P_{\\mathrm{ent}}/P_{\\mathrm{con}}) \\ge \\tau^*|7.0|#1E293B}}"
                                        .into(),
                                ),
                                shape: "gate".into(),
                                role: "accent".into(),
                            }],
                        },
                    ],
                    legend: vec![],
                },
            },
            BlueprintPanel {
                tag: "(c)".into(),
                title: "956k-Doc Recall vs. Latency".into(),
                width_weight: 1.1,
                content: PanelContent::ParetoChart {
                    xlabel: "Median Query Latency (ms, log)".into(),
                    ylabel: "Pooled R@1".into(),
                    log_x: true,
                    x_min: Some(0.25),
                    x_max: Some(35.0),
                    y_min: Some(0.15),
                    y_max: Some(0.50),
                    better_corner: Some("top_left".into()),
                    curves: vec![ParetoCurve {
                        name: "CCK-Scale (256B)".into(),
                        points: vec![
                            (0.68, 0.308, None),
                            (2.74, 0.417, Some("gamma=0.60".into())),
                            (20.18, 0.457, None),
                        ],
                        is_ours: true,
                        dashed: false,
                        color_idx: Some(0),
                    }],
                    points: vec![
                        ParetoPoint {
                            label: "Carmel-01".into(),
                            x: 0.52,
                            y: 0.222,
                            is_ours: false,
                            color_idx: Some(2),
                            marker: Some("triangle".into()),
                        },
                        ParetoPoint {
                            label: "DeMoura-05".into(),
                            x: 1.95,
                            y: 0.307,
                            is_ours: false,
                            color_idx: Some(3),
                            marker: Some("diamond".into()),
                        },
                        ParetoPoint {
                            label: "Blanco-10".into(),
                            x: 21.4,
                            y: 0.462,
                            is_ours: false,
                            color_idx: Some(4),
                            marker: Some("square".into()),
                        },
                        ParetoPoint {
                            label: "BM25-trunc".into(),
                            x: 19.76,
                            y: 0.458,
                            is_ours: false,
                            color_idx: Some(5),
                            marker: Some("circle".into()),
                        },
                    ],
                },
            },
        ],
    };

    let html = compile_figure_blueprint_html(&spec).expect("compile blueprint");
    assert!(!html.contains("class=\"ab-shared-legend\""));
    let mut pair = spec.clone();
    pair.panels = vec![spec.panels[2].clone(); 2];
    pair.panels[0].width_weight = 2.0;
    let shared = compile_figure_blueprint_html(&pair).unwrap();
    assert!(shared.contains(r#"class="ab-shared-legend""#));
    assert_eq!(shared.matches("CCK-Scale (256B)").count(), 1);
    assert!(shared.contains("flex-wrap: wrap; justify-content: center"));
    if let PanelContent::ParetoChart { curves, .. } = &mut pair.panels[1].content {
        curves[0].color_idx = Some(1);
    }
    let local = compile_figure_blueprint_html(&pair).unwrap();
    assert_eq!(local.matches("CCK-Scale (256B)").count(), 2);
    assert!(html.contains("@page { size: 165.0mm 68.0mm; margin: 0; }"));
    assert!(html.contains("{{MATH:D_{\\max}(N)"));
    assert!(!html.contains("✓") && !html.contains("✗"));
    // Expand macros and confirm zero unresolved macros remain
    let expanded = crate::research::figure_math::expand_math_macros(&html);
    assert!(!expanded.contains("{{MATH:"));
}

#[test]
fn long_scatter_and_threshold_labels_never_panic_on_clamp() {
    let long_scatter_label = "A".repeat(50);
    let long_threshold_label = "T".repeat(80);
    let spec = FigureBlueprintSpec {
        width_mm: 160.0,
        height_mm: 64.0,
        theme: AcademicTheme::Editorial,
        layout: "row".into(),
        panel_dividers: false,
        panels: vec![
            BlueprintPanel {
                tag: "(a)".into(),
                title: "Long Scatter Labels".into(),
                width_weight: 1.0,
                content: PanelContent::ShiftScatter {
                    xlabel: "False-claim rate (%)".into(),
                    ylabel: "Hit rate (%)".into(),
                    x_min: Some(0.0),
                    x_max: Some(40.0),
                    y_min: Some(0.0),
                    y_max: Some(100.0),
                    before_label: Some("Before".into()),
                    after_label: Some("After".into()),
                    points: vec![ShiftPoint {
                        label: long_scatter_label.clone(),
                        x0: 30.0,
                        y0: 25.0,
                        x1: 5.0,
                        y1: 92.0,
                    }],
                },
            },
            BlueprintPanel {
                tag: "(b)".into(),
                title: "Long Threshold Labels".into(),
                width_weight: 1.0,
                content: PanelContent::TokenMaskGrid {
                    query_label: None,
                    tokens: vec![
                        TokenScoreCell {
                            token: "tok1".into(),
                            metric_label: "0.9".into(),
                            magnitude: 0.9,
                            state: "keep".into(),
                        },
                        TokenScoreCell {
                            token: "tok2".into(),
                            metric_label: "0.2".into(),
                            magnitude: 0.2,
                            state: "prune".into(),
                        },
                    ],
                    threshold_label: Some(long_threshold_label.clone()),
                    threshold_fraction: Some(0.5),
                    mask_title: None,
                    mask_rows: Vec::new(),
                    mask_legend: Vec::new(),
                    memory_title: None,
                    memory_segments: Vec::new(),
                    equation_latex: None,
                },
            },
        ],
    };

    let html = compile_figure_blueprint_html(&spec).expect("long labels must not panic");
    assert!(html.contains(&long_scatter_label));
    assert!(html.contains(&long_threshold_label));
}

#[test]
fn clamp_or_center_handles_inverted_bounds_and_non_finite_inputs() {
    assert_eq!(clamp_or_center(10.0, 20.0, 40.0), 20.0);
    assert_eq!(clamp_or_center(30.0, 20.0, 40.0), 30.0);
    assert_eq!(clamp_or_center(50.0, 20.0, 40.0), 40.0);
    // Inverted range centers cleanly instead of panicking.
    assert_eq!(clamp_or_center(10.0, 120.0, 40.0), 80.0);
    // Non-finite inputs never panic.
    assert_eq!(clamp_or_center(f64::NAN, 10.0, 30.0), 20.0);
    assert_eq!(clamp_or_center(f64::INFINITY, 10.0, 30.0), 20.0);
    assert_eq!(clamp_or_center(5.0, f64::NAN, 30.0), 5.0);
    assert_eq!(clamp_or_center(f64::NAN, f64::NAN, f64::INFINITY), 0.0);
}
