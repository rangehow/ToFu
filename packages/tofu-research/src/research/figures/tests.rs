use super::*;
use crate::research::figure_depth_audit::FigureRole;
use serde_json::json;
use std::collections::BTreeSet;

#[test]
fn math_aware_escape_preserves_inline_math_and_escapes_prose() {
    let s = "Rank-$r$ folding ($\\mathcal{O}(d)$) saves 87.5% KV_cache at 2.9× speed";
    let out = tex_escape_math_aware(s);
    assert!(out.contains("$r$"), "{out}");
    assert!(out.contains("$\\mathcal{O}(d)$"), "{out}");
    assert!(out.contains(r"87.5\%"), "{out}");
    assert!(out.contains(r"KV\_cache"), "{out}");
    assert!(out.contains(r"$\times$"), "{out}");

    // Lone unclosed dollar is escaped safely.
    assert_eq!(
        tex_escape_math_aware("Cost $12 per run"),
        r"Cost \$12 per run"
    );
}

#[test]
fn csv_chart_respects_the_declared_roles_even_for_one_point_per_method() {
    let tex =
        render_csv_auto_figure("series,x,y\nBaseline,10,70\nVariant,10,86", "x", "y").unwrap();
    assert!(
        tex.contains("title={x = 10}") && tex.contains("(0,70)") && tex.contains("(1,86)"),
        "{tex}"
    );
    let line =
        render_csv_auto_figure("series,x,y\nBaseline,10,70\nVariant,12,86", "x", "y").unwrap();
    assert!(
        line.contains("(10,70)") && line.contains("(12,86)"),
        "{line}"
    );
    let bars =
        render_csv_auto_figure("method,score,std\nBaseline,70,3\nVariant,86,1", "x", "y").unwrap();
    assert!(
        bars.contains("ylabel={score}") && bars.contains("ybar"),
        "{bars}"
    );
}

#[test]
fn csv_chart_never_drops_bad_observations_or_coerces_error_columns() {
    for bad in [
        "Variant,NaN,1",
        "Variant,86,-1",
        "Variant,86,NA",
        "Variant,86",
        "Variant,86,1,2",
        ",86,1",
    ] {
        let csv = format!("method,score,err\nBaseline,70,3\n{bad}\nOther,79,2");
        assert!(render_csv_auto_figure(&csv, "x", "y").is_none(), "{bad}");
    }
}

#[test]
fn multi_series_csv_renders_exact_coordinates_ci_bounds_and_balanced_envs() {
    let csv = "method,tokens,acc,std\nBaseline,1,68.2,1.1\nBaseline,4,71.5,0.9\nOurs,1,74.1,0.7\nOurs,4,82.4,0.5\n";
    let tex = render_csv_auto_figure(csv, "x", "y").unwrap();
    assert_eq!(tex.matches("\\begin{tikzpicture}").count(), 1);
    assert_eq!(tex.matches("\\end{tikzpicture}").count(), 1);
    assert_eq!(tex.matches("\\begin{axis}").count(), 1);
    assert_eq!(tex.matches("\\end{axis}").count(), 1);
    assert!(tex.contains("xlabel={tokens}"), "{tex}");
    assert!(tex.contains("ylabel={acc}"), "{tex}");
    // Exact central coordinates for both series
    assert!(
        tex.contains("(1,68.2)") && tex.contains("(4,71.5)"),
        "{tex}"
    );
    assert!(
        tex.contains("(1,74.1)") && tex.contains("(4,82.4)"),
        "{tex}"
    );
    // Exact CI band upper/lower envelope points (y +/- std)
    assert!(
        tex.contains("(1,69.3)") && tex.contains(&format!("(1,{})", 68.2_f64 - 1.1)),
        "{tex}"
    );
    assert!(
        tex.contains("(4,82.9)") && tex.contains("(4,81.9)"),
        "{tex}"
    );
    assert!(tex.contains("fill between"), "{tex}");
    assert!(tex.contains("\\textbf{Ours}"), "{tex}");
    assert!(tex.contains("Baseline"), "{tex}");
    assert!(tex.contains("axis x line*=bottom"), "{tex}");

    // 2-column categorical CSV falls back to bar chart with exact bar heights
    let bar_csv = "method,score,err\nDense,71.2,0.4\nSparse,78.9,0.3\n";
    let bar_tex = render_csv_auto_figure(bar_csv, "method", "score").unwrap();
    assert!(bar_tex.contains("ybar"), "{bar_tex}");
    assert!(
        bar_tex.contains("(Dense,71.2)") || bar_tex.contains("71.2"),
        "{bar_tex}"
    );
    assert!(bar_tex.contains("78.9"), "{bar_tex}");
    assert!(render_csv_auto_figure("only_one_line", "x", "y").is_none());
}

#[test]
fn tex_escape_fmt_num_and_palette_invariants() {
    assert_eq!(
        tex_escape(r"100% of a_b & #1 $x^2$ ~ {k} \end"),
        r"100\% of a\_b \& \#1 \$x\textasciicircum{}2\$ \textasciitilde{} \{k\} \textbackslash{}end"
    );
    assert_eq!(fmt_num(3.500, 3), "3.5");
    assert_eq!(fmt_num(-0.0001, 2), "0");
    assert_eq!(fmt_num(42.0, 0), "42");
    assert_eq!(fmt_num(f64::NAN, 2), "0");
    assert_eq!(fmt_num(f64::INFINITY, 2), "0");

    assert_eq!(
        PalettePreset::from_name(Some("okabe-ito")),
        PalettePreset::OkabeIto
    );
    assert_eq!(
        PalettePreset::from_name(Some("colorblind")),
        PalettePreset::OkabeIto
    );
    assert_eq!(PalettePreset::from_name(None), PalettePreset::Editorial);
    let standalone = wrap_standalone_tex(
        r"\begin{tikzpicture}\end{tikzpicture}",
        PalettePreset::OkabeIto,
    );
    assert!(standalone.contains("\\definecolor{tofuPrimary}{HTML}{0072B2}"));
    assert!(standalone.contains("\\documentclass[border=5pt]{standalone}"));
}

#[test]
fn booktabs_table_uses_adjustbox_zero_overhang_and_excludes_oracle_from_rank() {
    let spec = TableSpec {
        caption: "Main comparison on benchmarks.".into(),
        label: "tab:main".into(),
        wide: true,
        caption_below: false,
        footnote: None,
        column_groups: vec![ColumnGroup {
            title: "Reasoning".into(),
            span: 2,
        }],
        columns: vec![
            TableColumn {
                name: "Acc".into(),
                higher_is_better: Some(true),
                decimals: Some(1),
            },
            TableColumn {
                name: "Latency (ms)".into(),
                higher_is_better: Some(false),
                decimals: Some(1),
            },
        ],
        rows: vec![
            TableRow {
                method: "Oracle".into(),
                citation: None,
                is_ours: false,
                is_oracle: true,
                rule_before: false,
                group_header: None,
                cells: vec![TableCell::Number(95.0), TableCell::Number(50.0)],
            },
            TableRow {
                method: "Baseline A".into(),
                citation: Some("smith2025".into()),
                is_ours: false,
                is_oracle: false,
                rule_before: true,
                group_header: None,
                cells: vec![
                    TableCell::Metric {
                        value: 74.2,
                        std: Some(0.4),
                        delta: None,
                    },
                    TableCell::Number(18.5),
                ],
            },
            TableRow {
                method: "Ours".into(),
                citation: None,
                is_ours: true,
                is_oracle: false,
                rule_before: true,
                group_header: None,
                cells: vec![
                    TableCell::Metric {
                        value: 81.6,
                        std: Some(0.2),
                        delta: Some(7.4),
                    },
                    TableCell::Number(11.2),
                ],
            },
        ],
    };
    let tex = render_booktabs_table_tex(&spec);
    assert!(
        tex.contains("\\begin{adjustbox}{max width=\\linewidth}"),
        "{tex}"
    );
    assert!(!tex.contains("\\resizebox"), "{tex}");
    assert!(tex.contains("\\rowcolor{tofuTintBlue}"), "{tex}");
    assert!(
        !tex.contains("[0pt][0pt]"),
        "no white inter-column rowcolor gaps: {tex}"
    );
    assert!(tex.contains("\\textbf{81.6}"), "{tex}");
    assert!(tex.contains("\\underline{74.2}"), "{tex}");
    assert!(tex.contains("\\textbf{11.2}"), "{tex}");
    assert!(
        !tex.contains("\\textbf{95.0}"),
        "oracle must not steal bold rank: {tex}"
    );
    // 3 total columns (method + 2 metrics) stays single-column even when `wide: true`.
    assert!(tex.contains("\\begin{table}[t]"), "{tex}");
    assert!(!tex.contains("\\begin{table*}"), "{tex}");
}

#[test]
fn float_captions_leave_numbering_to_the_template() {
    for caption in [
        "Figure 1. Same data.",
        "Fig. 1: Same data.",
        "FIGURE 1: Same data.",
    ] {
        let tex = wrap_figure_float("opening", caption, "fig:overview", false);
        assert!(tex.contains(r"\caption{Same data.}"), "{tex}");
    }
    for caption in [
        "Figure 1 shows the split.",
        "Figure 1.5 is a threshold.",
        "Figure 1.",
    ] {
        let tex = wrap_figure_float("opening", caption, "fig:overview", false);
        assert!(tex.contains(caption));
    }
}

#[test]
fn wrap_figure_float_caps_height_and_wide_table_requires_five_columns() {
    let wide_fig = wrap_figure_float("figures/f1", "Cap.", "fig:1", true);
    assert!(wide_fig.contains("\\begin{figure*}[t]"), "{wide_fig}");
    assert!(
        wide_fig.contains("max totalheight=0.58\\textheight,keepaspectratio"),
        "{wide_fig}"
    );
    let narrow_fig = wrap_figure_float("figures/f2", "Cap.", "fig:2", false);
    assert!(narrow_fig.contains("\\begin{figure}[t]"), "{narrow_fig}");
    assert!(
        narrow_fig.contains("max totalheight=0.62\\textheight,keepaspectratio"),
        "{narrow_fig}"
    );

    let make_spec = |n_metrics: usize| TableSpec {
        caption: "Comparison.".into(),
        label: "tab:cmp".into(),
        wide: true,
        caption_below: false,
        footnote: None,
        column_groups: Vec::new(),
        columns: (0..n_metrics)
            .map(|i| TableColumn {
                name: format!("M{i}"),
                higher_is_better: Some(true),
                decimals: Some(1),
            })
            .collect(),
        rows: vec![TableRow {
            method: "Ours".into(),
            citation: None,
            is_ours: true,
            is_oracle: false,
            rule_before: false,
            group_header: None,
            cells: (0..n_metrics).map(|_| TableCell::Number(1.0)).collect(),
        }],
    };
    let four_col = render_booktabs_table_tex(&make_spec(3));
    assert!(four_col.contains("\\begin{table}[t]"), "{four_col}");
    assert!(!four_col.contains("\\begin{table*}"), "{four_col}");
    let five_col = render_booktabs_table_tex(&make_spec(4));
    assert!(five_col.contains("\\begin{table*}[t]"), "{five_col}");
}

#[test]
fn new_ccfa_archetypes_architecture_stacked_radar_case_algorithm_takeaway_emit_valid_tex() {
    let arch = render_figure_spec_json(&json!({
        "kind": "architecture_flow",
        "input": {"title": "Input $\\mathbf{X}$", "subtitle": "$\\mathbb{R}^{L \\times d}$"},
        "branches": [
            {"name": "Compressed Path", "blocks": [{"title": "Block Pool", "role": "novel"}]},
            {"name": "Sliding Window", "blocks": [{"title": "Local Attn", "role": "frozen"}]},
            {"name": "Spectral Fold", "blocks": [{"title": "Rank-$r$ Fold", "role": "invariant"}]}
        ],
        "fusion_op": "$\\oplus$",
        "fusion_label": "Gated Merge",
        "output": {"title": "Output $\\mathbf{O}$", "role": "output"},
        "residual_label": "Skip connection",
        "show_legend": true
    }))
    .unwrap();
    assert!(
        arch.contains("opNode") && arch.contains("$\\oplus$"),
        "{arch}"
    );

    let stacked = render_figure_spec_json(&json!({
        "kind": "stacked_bar",
        "categories": ["Full-KV", "SnapKV", "SpecFold"],
        "ylabel": "Latency (ms)",
        "components": [
            {"name": "KV Load", "values": [24.0, 9.2, 4.1]},
            {"name": "Attention", "values": [11.5, 6.4, 4.3]},
            {"name": "FFN", "values": [6.3, 5.8, 5.8]}
        ],
        "show_totals": true
    }))
    .unwrap();
    assert!(stacked.contains("ybar stacked"), "{stacked}");

    let radar = render_figure_spec_json(&json!({
        "kind": "radar",
        "axes": ["QA", "Code", "NIAH", "Math", "Speed"],
        "series": [
            {"name": "Ours", "values": [82.1, 76.9, 97.6, 80.5, 92.0], "is_ours": true},
            {"name": "SnapKV", "values": [63.4, 65.2, 79.4, 68.0, 62.0]}
        ]
    }))
    .unwrap();
    assert!(radar.contains("\\filldraw"), "{radar}");

    let qcase = render_figure_spec_json(&json!({
        "kind": "qualitative_case",
        "prompt_header": "128K Multi-Hop Query",
        "prompt_body": "Which treaty clause governed port tariffs in 1894?",
        "baseline_title": "(a) SnapKV (Hard Eviction)",
        "baseline_body": "Evicted mid-document bridge tokens; hallucinated clause 4.",
        "baseline_verdict": "Incorrect: bridge key evicted at step 48K",
        "ours_title": "(b) SpecFold (Ours)",
        "ours_body": "Retained Gram subspace for bridge keys; retrieved clause 9b verbatim.",
        "ours_verdict": "Exact match (12.5% KV budget)"
    }))
    .unwrap();
    assert!(
        qcase.contains("tofuTintCoral") && qcase.contains("tofuTintBlue"),
        "{qcase}"
    );

    let algo = render_algorithm_tex(&AlgorithmSpec {
        title: "Streaming Spectral Folding".into(),
        label: "alg:fold".into(),
        inputs: vec!["Key-value chunk $(\\mathbf{K}_e, \\mathbf{V}_e)$".into()],
        outputs: vec!["Folded basis $(\\widehat{\\mathbf{K}}_r, \\widehat{\\mathbf{V}}_r)$".into()],
        steps: vec![
            AlgorithmStep {
                kind: "for".into(),
                text: "chunk $c = 1, \\dots, T/B$".into(),
                comment: Some("$\\mathcal{O}(B d r)$".into()),
            },
            AlgorithmStep {
                kind: "stmt".into(),
                text: "Update rank-$r$ subspace $\\mathbf{Q}_r$".into(),
                comment: None,
            },
            // Intentionally omit endfor to verify auto-closure!
            AlgorithmStep {
                kind: "return".into(),
                text: "$(\\widehat{\\mathbf{K}}_r, \\widehat{\\mathbf{V}}_r)$".into(),
                comment: None,
            },
        ],
        complexity: Some("$\\mathcal{O}(d r)$ per token".into()),
        wide: false,
    });
    assert!(
        (algo.contains("\\FOR{") || algo.contains("\\FOR[")) && algo.contains("\\ENDFOR"),
        "{algo}"
    );

    let box_tex = render_takeaway_box_tex(&TakeawayBoxSpec {
        title: "Key Finding 1".into(),
        body:
            "Preserving $\\mathbf{K}_e^\\top \\mathbf{V}_e$ eliminates 96% of long-context logit drift."
                .into(),
        tone: Some("finding".into()),
    });
    assert!(
        box_tex.contains("tofuTeal") && box_tex.contains(r"96\%"),
        "{box_tex}"
    );
}

#[test]
fn wcag_heatmap_contrast_switches_cleanly_at_high_tint() {
    assert_eq!(
        heatmap_text_color(PalettePreset::Editorial, 35.0),
        "tofuInk"
    );
    assert_eq!(
        heatmap_text_color(PalettePreset::Editorial, 58.0),
        "tofuInk"
    );
    assert_eq!(heatmap_text_color(PalettePreset::Editorial, 82.0), "white");
}

#[test]
fn forgiving_serde_accepts_natural_weak_model_shorthand() {
    // Bare numbers in BarDatum + object reference_line
    let bar = render_figure_spec_json(&json!({
        "kind": "bar",
        "categories": ["Full", "Ablated"],
        "ylabel": "Acc (%)",
        "reference_line": {"label": "Oracle", "y": 85.4},
        "series": [{"name": "32K", "values": [84.2, 75.8]}]
    }))
    .unwrap();
    assert!(bar.contains("Oracle") && bar.contains("84.2"), "{bar}");

    // Bare strings in DiagramBlock + omitted callouts
    let pc = render_figure_spec_json(&json!({
        "kind": "paradigm_contrast",
        "prior_title": "(a) Prior",
        "prior_steps": ["Stream", "Drop"],
        "ours_title": "(b) Ours",
        "ours_steps": ["Stream", "Fold"]
    }))
    .unwrap();
    assert!(pc.contains("Stream") && pc.contains("Fold"), "{pc}");

    // Reversed [y, label] reference_line + tuple points in LineChart
    let ln = render_figure_spec_json(&json!({
        "kind": "line",
        "xlabel": "Ctx",
        "ylabel": "Acc",
        "reference_line": [84.8, "Full-KV"],
        "series": [{"name": "Ours", "points": [[8, 84.4, 0.5], [128, 82.1, 0.8]]}]
    }))
    .unwrap();
    assert!(ln.contains("Full-KV") && ln.contains("82.1"), "{ln}");

    // Bare string TableColumn + TableRow `name`/`values` aliases
    let tab: TableSpec = serde_json::from_value(json!({
        "title": "Summary.",
        "columns": ["QA", {"header": "Lat", "direction": "lower"}],
        "rows": [{"name": "Ours", "is_ours": true, "values": [82.1, 14.2]}]
    }))
    .unwrap();
    assert!(render_booktabs_table_tex(&tab).contains("\\textbf{Ours}"));

    // Live LaTeX cross-references and formatting macros inside takeaway boxes must stay live!
    assert_eq!(
        tex_escape_math_aware(r"See Theorem~\ref{thm:bound} and \textsc{SpecFold} (96.8%)."),
        r"See Theorem~\ref{thm:bound} and \textsc{SpecFold} (96.8\%)."
    );

    // Already-escaped `\%`, `\&`, `\_` in JSON labels must NOT double-escape to `\textbackslash{}\%`!
    assert_eq!(
        tex_escape_math_aware(r"Quality (\%, higher is better) & R\&D"),
        r"Quality (\%, higher is better) \& R\&D"
    );

    // Stringified `delta: "+18.7"` & group-inferred higher-is-better ranking in TableSpec
    let tab2: TableSpec = serde_json::from_value(json!({
        "caption": "Main results.",
        "column_groups": [{"title": "Quality (\\%, higher is better)", "span": 1}],
        "columns": ["QA"],
        "rows": [
            {"method": "SnapKV", "cells": [{"value": 63.4, "std": "1.5"}]},
            {"method": "SpecFold", "is_ours": true, "cells": [{"value": "82.1", "std": 0.8, "delta": "+18.7"}]}
        ]
    }))
    .unwrap();
    let tab2_tex = render_booktabs_table_tex(&tab2);
    assert!(
        tab2_tex.contains(r"\textbf{Quality (\%, higher is better)}")
            && !tab2_tex.contains(r"\textbackslash{}\%"),
        "{tab2_tex}"
    );
    assert!(
        tab2_tex.contains(r"\textbf{82.10}") && tab2_tex.contains("(+18.70)"),
        "group-header direction must bold best cell: {tab2_tex}"
    );

    // Boolean `residual_skip: true`, long-word auto-widening (`Eigendecomposition`), and
    // prose table citation notes (`"dense baseline"`) must render safely without LaTeX errors!
    let pipe = render_figure_spec_json(&json!({
        "kind": "staged_pipeline",
        "residual_skip": true,
        "stages": [
            {"stage_name": "1. Probe", "blocks": [{"title": "Eigendecomposition", "subtitle": "$G_h = U\\Lambda U^\\top$"}]},
            {"stage_name": "2. Fold", "blocks": [{"title": "Fold"}]}
        ]
    }))
    .unwrap();
    assert!(
        pipe.contains("Residual skip") && pipe.contains("Eigendecomposition"),
        "{pipe}"
    );

    let tab3: TableSpec = serde_json::from_value(json!({
        "caption": "Oracle prose citation guard.",
        "columns": ["QA"],
        "rows": [{"method": "Full-KV", "is_oracle": true, "citation": "dense baseline", "cells": [84.8]}]
    }))
    .unwrap();
    let tab3_tex = render_booktabs_table_tex(&tab3);
    assert!(
        !tab3_tex.contains("\\citep{dense baseline}") && tab3_tex.contains("(dense baseline)"),
        "{tab3_tex}"
    );

    // String inputs/outputs + bare string steps + `caption` alias in AlgorithmSpec
    let alg: AlgorithmSpec = serde_json::from_value(json!({
        "caption": "SpecFold",
        "input": "Stream X",
        "output": "Folded KV",
        "steps": ["Compute SVD", {"kind": "return", "text": "$\\widehat{K}_r$"}]
    }))
    .unwrap();
    assert!(render_algorithm_tex(&alg).contains("\\REQUIRE Stream X"));
}

#[test]
fn paradigm_contrast_and_pipeline_diagrams_escape_latex_and_preserve_tikz_structure() {
    let contrast = render_figure_spec_json(&json!({
        "kind": "paradigm_contrast",
        "prior_title": "Standard 50% Heuristic_Pruning",
        "prior_steps": [
            {"title": "Dense Keys", "subtitle": "Full KV & Cache"},
            {"title": "Static Norm", "subtitle": "Ignores shift"},
            {"title": "Eviction", "subtitle": "Bridge tokens lost"}
        ],
        "failure_callout": "Fails on 100% multi_hop queries",
        "ours_title": "Spectral Routing (Ours)",
        "ours_steps": [
            {"title": "Query Stream", "subtitle": "Local cov"},
            {"title": "MP Edge", "subtitle": "Zero-param"},
            {"title": "Whitening", "subtitle": "Bounded error"}
        ],
        "invariant_callout": "Recall >= 99% under #1 bound"
    }))
    .unwrap();
    assert_eq!(contrast.matches("\\begin{tikzpicture}").count(), 1);
    assert_eq!(contrast.matches("\\end{tikzpicture}").count(), 1);
    assert_eq!(
        contrast
            .matches("\\begin{scope}[on background layer]")
            .count(),
        1
    );
    assert_eq!(contrast.matches("\\end{scope}").count(), 1);
    assert!(contrast.contains("badgeInv"), "{contrast}");
    // Special LaTeX characters in titles/subtitles/callouts must be escaped
    assert!(
        contrast.contains(r"Standard 50\% Heuristic\_Pruning"),
        "{contrast}"
    );
    assert!(contrast.contains(r"Full KV \& Cache"), "{contrast}");
    assert!(contrast.contains(r"100\% multi\_hop"), "{contrast}");
    assert!(contrast.contains(r"99\% under \#1 bound"), "{contrast}");

    // Staged pipeline dispatch + error contracts
    let pipeline = render_figure_spec_json(&json!({
        "kind": "staged_pipeline",
        "stages": [
            {
                "stage_name": "Stage_1 & 2",
                "blocks": [{"title": "Ingest", "subtitle": "Parse 100%", "role": "input"}],
                "edge_label": "tokens"
            },
            {
                "stage_name": "Audit",
                "blocks": [{"title": "Verify", "subtitle": "Check #refs", "role": "output"}]
            }
        ]
    }))
    .unwrap();
    assert_eq!(pipeline.matches("\\begin{tikzpicture}").count(), 1);
    assert_eq!(pipeline.matches("\\end{tikzpicture}").count(), 1);
    assert!(pipeline.contains(r"Stage\_1 \& 2"), "{pipeline}");
    assert!(pipeline.contains(r"Parse 100\%"), "{pipeline}");
    assert!(pipeline.contains(r"Check \#refs"), "{pipeline}");

    assert!(render_figure_spec_json(&json!({}))
        .unwrap_err()
        .contains("missing 'kind'"));
    assert!(render_figure_spec_json(&json!({"kind": "pie"}))
        .unwrap_err()
        .starts_with("unsupported figure kind: pie"));
}

#[test]
fn nature_and_acl_palettes_support_wcag_contrast_and_distinct_primary_hues() {
    assert_eq!(
        PalettePreset::from_name(Some("nature")),
        PalettePreset::Nature
    );
    assert_eq!(PalettePreset::from_name(Some("npg")), PalettePreset::Nature);
    assert_eq!(PalettePreset::from_name(Some("acl")), PalettePreset::Acl);
    assert_eq!(
        PalettePreset::from_name(Some("acl_classic")),
        PalettePreset::Acl
    );

    let nat_pre = PalettePreset::Nature.preamble_colors();
    let acl_pre = PalettePreset::Acl.preamble_colors();
    assert!(
        nat_pre.contains("3C5488") && nat_pre.contains("E64B35"),
        "{nat_pre}"
    );
    assert!(
        acl_pre.contains("003B73") && acl_pre.contains("B83A2D"),
        "{acl_pre}"
    );

    // WCAG contrast switches cleanly for Nature and ACL palettes too
    assert_eq!(heatmap_text_color(PalettePreset::Nature, 20.0), "tofuInk");
    assert_eq!(heatmap_text_color(PalettePreset::Nature, 85.0), "white");
    assert_eq!(heatmap_text_color(PalettePreset::Acl, 20.0), "tofuInk");
    assert_eq!(heatmap_text_color(PalettePreset::Acl, 85.0), "white");
}

#[test]
fn multipanel_generates_unique_legend_names_and_supports_2x2_grid() {
    let mk_panel = |title: &str| LineChartSpec {
        xlabel: "Budget".into(),
        ylabel: "F1".into(),
        title: Some(title.into()),
        log_x: false,
        reference_line: None,
        vertical_marker: None,
        annotations: vec![],
        series: vec![LineSeries {
            name: "Ours".into(),
            is_ours: true,
            dashed: false,
            points: vec![
                LinePoint {
                    x: 10.0,
                    y: 80.0,
                    err: None,
                },
                LinePoint {
                    x: 50.0,
                    y: 85.0,
                    err: None,
                },
            ],
        }],
        width_cm: None,
        height_cm: None,
        palette: None,
    };
    let mp1 = render_multipanel_line_tex(&MultiPanelSpec {
        panels: vec![mk_panel("QA"), mk_panel("Code")],
        palette: None,
        panel_width_cm: None,
        panel_height_cm: None,
    });
    let mp2 = render_multipanel_line_tex(&MultiPanelSpec {
        panels: vec![
            mk_panel("NIAH"),
            mk_panel("RULER"),
            mk_panel("Math"),
            mk_panel("Summ"),
        ],
        palette: None,
        panel_width_cm: None,
        panel_height_cm: None,
    });
    assert!(
        mp1.contains("legend to name=tofuLeg") && mp2.contains("legend to name=tofuLeg"),
        "must use scoped legend names"
    );
    for tex in [&mp1, &mp2] {
        assert!(tex.contains(r"\node[anchor=south] at (current bounding box.north)"));
    }
    let extract_leg = |s: &str| {
        let start = s.find("legend to name=").unwrap() + "legend to name=".len();
        let end = s[start..].find([',', '\n']).unwrap();
        s[start..start + end].to_string()
    };
    assert_ne!(
        extract_leg(&mp1),
        extract_leg(&mp2),
        "distinct multipanel figures MUST NOT clobber each other's legend name"
    );
    assert!(
        mp2.contains("group size=2 by 2"),
        "4-panel multipanel must arrange in a 2 by 2 grid: {mp2}"
    );
    assert!(mp1.contains("(a) QA") && mp1.contains("(b) Code"), "{mp1}");
}

#[test]
fn publication_upgrades_prevent_radar_spoke_collision_arch_overlap_and_table_rule_slits() {
    // 1. Radar ring labels must sit off the 90-degree spoke so they never hit top vertices!
    let radar = render_radar_chart_tex(&RadarChartSpec {
        axes: vec![
            "QA".into(),
            "Code".into(),
            "NIAH".into(),
            "Math".into(),
            "Speed".into(),
            "Mem".into(),
        ],
        min_val: Some(0.0),
        max_val: Some(100.0),
        series: vec![RadarSeries {
            name: "Ours".into(),
            values: vec![82.0, 77.0, 98.0, 80.0, 91.0, 88.0],
            is_ours: true,
        }],
        radius_cm: None,
        palette: None,
    });
    assert!(
        !radar.contains("at (90:"),
        "radar ring labels must not sit on the 90-degree vertical spoke: {radar}"
    );
    assert!(
        radar.contains("\\sffamily\\footnotesize\\bfseries"),
        "radar axis labels must stay sans-serif: {radar}"
    );

    // 2. Architecture flow must dynamically space branches based on wrapped block height.
    let arch = render_architecture_flow_tex(&ArchitectureFlowSpec {
        input: DiagramBlock {
            title: "Long Input Token Representation".into(),
            subtitle: Some("Streaming sequence $\\mathbb{R}^{L\\times d}$".into()),
            role: Some("input".into()),
        },
        branches: vec![
            ArchitectureBranch {
                name: "Branch A".into(),
                blocks: vec![DiagramBlock {
                    title: "Multi-Line Spectral Projection Operator".into(),
                    subtitle: Some("Rank-$r$ orthogonal Gram basis update".into()),
                    role: Some("novel".into()),
                }],
                edge_label: Some("global".into()),
            },
            ArchitectureBranch {
                name: "Branch B".into(),
                blocks: vec![DiagramBlock {
                    title: "Local Window".into(),
                    subtitle: Some("Exact cache".into()),
                    role: Some("frozen".into()),
                }],
                edge_label: Some("local".into()),
            },
        ],
        fusion_op: Some("$\\oplus$".into()),
        fusion_label: Some("Merge".into()),
        post_blocks: vec![],
        output: DiagramBlock {
            title: "Logits".into(),
            subtitle: None,
            role: Some("output".into()),
        },
        residual_label: Some("Skip".into()),
        show_legend: true,
        palette: None,
    });
    assert!(
        arch.contains("minimum height=") && arch.contains("current bounding box.south"),
        "architecture_flow must compute dynamic box heights and anchor legend to bounding box: {arch}"
    );

    // 3. Booktabs table eliminates rowcolor white rule slits, adds thin space before ±, and respects inferred direction for delta!
    let tab: TableSpec = serde_json::from_value(json!({
        "caption": "Latency comparison (lower is better).",
        "label": "tab:lat",
        "caption_below": true,
        "footnote": "Lower is better across 3 seeds.",
        "column_groups": [{"title": "Efficiency (lower is better)", "span": 1}],
        "columns": [{"name": "Latency $\\downarrow$", "decimals": 1}],
        "rows": [
            {"method": "Base", "cells": [21.4]},
            {"method": "Ours", "is_ours": true, "cells": [{"value": 14.2, "std": 0.3, "delta": -7.2}]}
        ]
    }))
    .unwrap();
    let tab_tex = render_booktabs_table_tex(&tab);
    assert!(
        tab_tex.contains("\\aboverulesep}{0pt}"),
        "must prevent white rowcolor slits: {tab_tex}"
    );
    assert!(
        tab_tex.contains("\\,{\\scriptsize"),
        "must insert thin space before +/-: {tab_tex}"
    );
    assert!(
        tab_tex.contains("\\color{tofuGain}(-7.2)"),
        "negative latency delta must be green tofuGain: {tab_tex}"
    );
    assert!(
        !tab_tex.contains("$\\downarrow$ $\\downarrow$"),
        "must not duplicate direction arrow: {tab_tex}"
    );
    assert!(
        tab_tex.find("\\end{tabular}").unwrap() < tab_tex.find("\\caption{").unwrap(),
        "caption_below must place caption after tabular: {tab_tex}"
    );
    assert!(
        tab_tex.contains("Lower is better across 3 seeds."),
        "{tab_tex}"
    );

    // 4. Composite supports 3 panels and compact nested paradigm contrast!
    let comp3 = render_figure_spec_json(&json!({
        "kind": "composite",
        "panels": [
            {"subcaption": "(a) Overview.", "spec": {"kind": "paradigm_contrast", "prior_title": "Prior", "prior_steps": ["A", "B"], "ours_title": "Ours", "ours_steps": ["A", "C"]}},
            {"subcaption": "Scaling.", "spec": {"kind": "line", "xlabel": "X", "ylabel": "Y", "log_x": true, "series": [{"name": "Ours", "is_ours": true, "points": [[8, 80], [16, 82], [32, 84]]}]}},
            {"subcaption": "Ablation.", "spec": {"kind": "bar", "categories": ["Full", "Base"], "ylabel": "Acc", "series": [{"name": "Acc", "values": [84, 72]}]}}
        ]
    })).unwrap();
    assert!(
        comp3.contains("\\textbf{(c)}"),
        "composite must support 3 panels: {comp3}"
    );
    assert!(
        !comp3.contains("\\textbf{(a)} (a)"),
        "must not duplicate (a) prefix: {comp3}"
    );
    assert!(
        comp3.contains("xtick={8,16,32}"),
        "log_x must emit exact clean data ticks: {comp3}"
    );
}

#[test]
fn concept_hero_contract_rejects_metrics_and_renders_concrete_stages() {
    let valid = json!({
        "kind": "concept_hero",
        "concrete_example": "A café remaking a spilled oat latte",
        "stages": [
            {"short_label": "Order slip", "role": "input"},
            {"short_label": "Steam milk", "role": "process"},
            {"short_label": "Pour espresso", "role": "process"},
            {"short_label": "Oat latte", "role": "output"}
        ]
    });
    let tex = render_figure_spec_json(&valid).unwrap();
    assert!(tex.contains("A café remaking a spilled oat latte"), "{tex}");
    assert!(tex.contains("\\textbf{Order slip}"), "{tex}");
    assert!(tex.contains("\\textbf{Oat latte}"), "{tex}");
    assert!(tex.contains("(n0.south) -- (n1.north)"), "{tex}");

    let mut numeric = valid.clone();
    numeric["stages"][1]["short_label"] = json!("84.2 91.7 73.0");
    let err = worked_example_errors(&serde_json::from_value::<WorkedExampleSpec>(numeric).unwrap());
    assert!(
        err.iter().any(|e| e.contains("contains a number")),
        "{err:?}"
    );

    let mut no_example = valid.clone();
    no_example["concrete_example"] = json!("");
    let err = render_figure_spec_json(&no_example).unwrap_err();
    assert!(err.contains("concrete_example"), "{err}");

    let mut bad_role = valid;
    bad_role["stages"][0]["role"] = json!("process");
    let err = render_figure_spec_json(&bad_role).unwrap_err();
    assert!(err.contains("role"), "{err}");
}

#[test]
fn paradigm_contrast_edges_are_axis_aligned() {
    let spec: ParadigmContrastSpec = serde_json::from_value(json!({
        "prior_title": "Prior",
        "prior_steps": ["Input", "Fold", "Drop"],
        "ours_title": "Ours",
        "ours_steps": ["Input", "Fold", "Keep"]
    }))
    .unwrap();
    let tex = render_paradigm_contrast_tex(&spec);
    let mut edges = 0;
    for line in tex.lines().filter(|l| l.contains("\\draw[flowArrow")) {
        edges += 1;
        let pts: Vec<(f64, f64)> = line
            .split('(')
            .skip(1)
            .filter_map(|seg| {
                let end = seg.find(')')?;
                let mut it = seg[..end].split(',');
                Some((
                    it.next()?.trim().parse().ok()?,
                    it.next()?.trim().parse().ok()?,
                ))
            })
            .collect();
        assert_eq!(pts.len(), 2, "edge must be a two-endpoint path: {line}");
        assert!(
            (pts[0].0 - pts[1].0).abs() < 1e-6 || (pts[0].1 - pts[1].1).abs() < 1e-6,
            "edge must be strictly horizontal or vertical: {line}"
        );
    }
    assert!(edges >= 4, "expected row edges, got {edges}");
    assert!(
        !tex.contains("++("),
        "relative diagonal edges are forbidden"
    );
}

#[test]
fn paradigm_contrast_box_width_tracks_labels_wraps_long_and_never_overlaps() {
    let short: ParadigmContrastSpec = serde_json::from_value(json!({
        "prior_title": "Prior", "prior_steps": ["A", "B"],
        "ours_title": "Ours", "ours_steps": ["C", "D"]
    }))
    .unwrap();
    let long: ParadigmContrastSpec = serde_json::from_value(json!({
        "prior_title": "Prior",
        "prior_steps": [
            "A deliberately long paradigm step label that must wrap across multiple lines",
            "B"
        ],
        "ours_title": "Ours",
        "ours_steps": ["C", "D"]
    }))
    .unwrap();
    let short_tex = render_paradigm_contrast_tex(&short);
    let long_tex = render_paradigm_contrast_tex(&long);
    let boxes = |tex: &str| -> Vec<(f64, f64, f64, f64)> {
        tex.lines()
            .filter(|l| l.contains("text width=") && l.contains(" at ("))
            .filter_map(|l| {
                let w = l
                    .split("text width=")
                    .nth(1)?
                    .split("cm")
                    .next()?
                    .parse()
                    .ok()?;
                let h = l
                    .split("minimum height=")
                    .nth(1)?
                    .split("cm")
                    .next()?
                    .parse()
                    .ok()?;
                let at = l.split(" at (").nth(1)?;
                let end = at.find(')')?;
                let mut it = at[..end].split(',');
                let x = it.next()?.trim().parse().ok()?;
                let y = it.next()?.trim().parse().ok()?;
                Some((x, y, w, h))
            })
            .collect()
    };
    let short_b = boxes(&short_tex);
    let long_b = boxes(&long_tex);
    assert_eq!(short_b.len(), 4);
    assert_eq!(long_b.len(), 4);
    assert!(
        long_b[0].2 > short_b[0].2,
        "long label must widen the box: {:?} vs {:?}",
        long_b,
        short_b
    );
    let linebreak: String = ['\\', '\\'].iter().collect();
    assert!(
        long_tex.contains(&linebreak),
        "long label must be wrapped with LaTeX line breaks: {long_tex}"
    );
    for row in [&short_b, &long_b] {
        for i in 0..row.len() {
            for j in (i + 1)..row.len() {
                let (x0, y0, w0, h0) = row[i];
                let (x1, y1, w1, h1) = row[j];
                assert!(
                    (x0 - x1).abs() >= (w0 + w1) * 0.5 - 1e-6
                        || (y0 - y1).abs() >= (h0 + h1) * 0.5 - 1e-6,
                    "boxes overlap: {row:?}"
                );
            }
        }
    }
}

#[test]
fn every_emitted_tofu_color_across_all_archetypes_is_defined_in_every_palette_preset() {
    let re_defined =
        regex::Regex::new(r"\\definecolor\{(tofu[A-Za-z0-9]+)\}\{HTML\}\{[0-9A-Fa-f]{6}\}")
            .expect("defined color regex");
    let re_tofu_ident = regex::Regex::new(r"\b(tofu[A-Z][A-Za-z0-9]*)\b").expect("ident regex");

    // Non-color TikZ node/length/legend identifiers that share the `tofu*` prefix.
    let non_color_idents: BTreeSet<&str> = [
        "tofuAnswerAnchor",
        "tofuAnswerTarget",
        "tofuCardWidth",
        "tofuCaseBox",
        "tofuPathOffset",
        "tofuPathWidth",
        "tofuPromptWidth",
    ]
    .into_iter()
    .collect();

    let rendered_outputs: Vec<(&str, String)> = vec![
        (
            "line",
            render_figure_spec_json(&json!({
                "kind": "line",
                "xlabel": "Budget",
                "ylabel": "Acc (%)",
                "reference_line": ["Oracle", 90.0],
                "vertical_marker": [16.0, "Sweet spot"],
                "annotations": [{"x": 16.0, "y": 84.0, "label": "Best"}],
                "series": [
                    {"name": "Ours", "is_ours": true, "points": [[8, 80.0, 0.5], [16, 84.0, 0.4]]},
                    {"name": "Base", "points": [[8, 70.0, 0.6], [16, 74.0, 0.5]]}
                ]
            }))
            .unwrap(),
        ),
        (
            "bar",
            render_figure_spec_json(&json!({
                "kind": "bar",
                "categories": ["Full", "No-Gate"],
                "ylabel": "Acc (%)",
                "reference_line": ["Oracle", 88.0],
                "series": [{"name": "Ours", "values": [[84.0, 0.5], [75.0, 0.6]]}]
            }))
            .unwrap(),
        ),
        (
            "stacked_bar",
            render_figure_spec_json(&json!({
                "kind": "stacked_bar",
                "categories": ["Full", "Ours"],
                "ylabel": "ms",
                "components": [
                    {"name": "Load", "values": [20.0, 5.0]},
                    {"name": "Compute", "values": [10.0, 6.0]}
                ],
                "show_totals": true
            }))
            .unwrap(),
        ),
        (
            "pareto",
            render_figure_spec_json(&json!({
                "kind": "pareto",
                "xlabel": "Latency (ms)",
                "ylabel": "Acc (%)",
                "points": [
                    {"label": "Base", "cost": 20.0, "score": 75.0},
                    {"label": "Ours", "cost": 8.0, "score": 85.0, "is_ours": true}
                ]
            }))
            .unwrap(),
        ),
        (
            "multipanel",
            render_figure_spec_json(&json!({
                "kind": "multipanel",
                "panels": [
                    {"xlabel": "X", "ylabel": "Y", "title": "A", "series": [{"name": "Ours", "is_ours": true, "points": [[1, 2], [2, 4]]}]},
                    {"xlabel": "X", "ylabel": "Y", "title": "B", "series": [{"name": "Ours", "is_ours": true, "points": [[1, 3], [2, 5]]}]}
                ]
            }))
            .unwrap(),
        ),
        (
            "heatmap",
            render_figure_spec_json(&json!({
                "kind": "heatmap",
                "row_labels": ["R1", "R2"],
                "col_labels": ["C1", "C2"],
                "values": [[0.2, 0.85], [0.5, 0.95]]
            }))
            .unwrap(),
        ),
        (
            "radar",
            render_figure_spec_json(&json!({
                "kind": "radar",
                "axes": ["A", "B", "C", "D"],
                "series": [
                    {"name": "Ours", "values": [80, 90, 85, 88], "is_ours": true},
                    {"name": "Base", "values": [60, 70, 65, 68]}
                ]
            }))
            .unwrap(),
        ),
        (
            "concept_hero",
            render_figure_spec_json(&json!({
                "kind": "concept_hero",
                "concrete_example": "A café remaking a spilled oat latte",
                "stages": [
                    {"short_label": "Order slip", "role": "input"},
                    {"short_label": "Steam milk", "role": "process"},
                    {"short_label": "Oat latte", "role": "output"}
                ]
            }))
            .unwrap(),
        ),
        (
            "paradigm_contrast",
            render_figure_spec_json(&json!({
                "kind": "paradigm_contrast",
                "prior_title": "Prior",
                "prior_steps": ["In", "Drop"],
                "failure_callout": "Drops bridge",
                "ours_title": "Ours",
                "ours_steps": ["In", "Keep"],
                "invariant_callout": "Preserves bridge"
            }))
            .unwrap(),
        ),
        (
            "staged_pipeline",
            render_figure_spec_json(&json!({
                "kind": "staged_pipeline",
                "residual_skip": true,
                "stages": [
                    {"stage_name": "Stage 1", "blocks": [{"title": "Encode", "role": "input"}]},
                    {"stage_name": "Stage 2", "blocks": [{"title": "Gate", "role": "novel"}]},
                    {"stage_name": "Stage 3", "blocks": [{"title": "Decode", "role": "output"}]}
                ]
            }))
            .unwrap(),
        ),
        (
            "architecture_flow",
            render_figure_spec_json(&json!({
                "kind": "architecture_flow",
                "input": {"title": "Input", "role": "input"},
                "branches": [
                    {"name": "A", "blocks": [{"title": "Fast", "role": "novel"}]},
                    {"name": "B", "blocks": [{"title": "Slow", "role": "frozen"}]}
                ],
                "output": {"title": "Out", "role": "output"},
                "residual_label": "Skip",
                "show_legend": true
            }))
            .unwrap(),
        ),
        (
            "qualitative_case",
            render_figure_spec_json(&json!({
                "kind": "qualitative_case",
                "prompt_header": "Prompt",
                "prompt_body": "Question?",
                "baseline_title": "Base",
                "baseline_body": "Wrong",
                "baseline_verdict": "Fail",
                "ours_title": "Ours",
                "ours_body": "Right",
                "ours_verdict": "Pass"
            }))
            .unwrap(),
        ),
        (
            "annotated_graphic_all_tones",
            render_figure_spec_json(&json!({
                "kind": "annotated_graphic",
                "image_path": "figs/plate.png",
                "title": "Plate",
                "subtitle": "Sub",
                "takeaway": "Takeaway summary",
                "highlights": [
                    {"x1": 0.1, "y1": 0.1, "x2": 0.4, "y2": 0.4, "label": "P", "tone": "primary"},
                    {"x1": 0.5, "y1": 0.1, "x2": 0.9, "y2": 0.4, "label": "A", "tone": "accent"}
                ],
                "callouts": [
                    {"x": 0.2, "y": 0.7, "label": "G", "tone": "gain", "target_x": 0.3, "target_y": 0.5},
                    {"x": 0.5, "y": 0.7, "label": "L", "tone": "loss"},
                    {"x": 0.8, "y": 0.7, "label": "N", "tone": "neutral"}
                ]
            }))
            .unwrap(),
        ),
        (
            "illustrated_hero",
            render_figure_spec_json(&json!({
                "kind": "illustrated_hero",
                "headline": "Sparse Routing",
                "image_path": "figs/hero.png",
                "panel_label": "(a)",
                "callouts": [
                    {"x": 0.2, "y": 0.5, "label": "Keep", "tone": "success"},
                    {"x": 0.8, "y": 0.5, "label": "Drop", "tone": "failure"}
                ],
                "mechanism_steps": [
                    {"title": "In", "role": "input"},
                    {"title": "Fold", "role": "novel"},
                    {"title": "Out", "role": "output"}
                ],
                "key_insight": "Exact recall under tight budgets"
            }))
            .unwrap(),
        ),
        (
            "illustrated_contrast",
            render_figure_spec_json(&json!({
                "kind": "illustrated_contrast",
                "prior_title": "Prior",
                "prior_image_path": "figs/prior.png",
                "prior_verdict": "Fails",
                "prior_callouts": [{"x": 0.3, "y": 0.5, "label": "Lost", "tone": "loss"}],
                "ours_title": "Ours",
                "ours_image_path": "figs/ours.png",
                "ours_verdict": "Succeeds",
                "ours_callouts": [{"x": 0.7, "y": 0.5, "label": "Kept", "tone": "gain"}],
                "bridge_label": "Fix",
                "takeaway": "Overall improvement"
            }))
            .unwrap(),
        ),
        (
            "takeaway_box",
            render_takeaway_box_tex(&TakeawayBoxSpec {
                title: "Finding".into(),
                body: "Result holds.".into(),
                tone: Some("finding".into()),
            }),
        ),
        (
            "booktabs_table",
            render_booktabs_table_tex(&serde_json::from_value(json!({
                "caption": "Results.",
                "columns": ["Acc"],
                "rows": [
                    {"method": "Base", "cells": [70.0]},
                    {"method": "Ours", "is_ours": true, "cells": [{"value": 85.0, "delta": 15.0}]}
                ]
            })).unwrap()),
        ),
    ];

    let all_presets = [
        PalettePreset::Editorial,
        PalettePreset::OkabeIto,
        PalettePreset::Nature,
        PalettePreset::Acl,
    ];
    for preset in all_presets {
        let preamble = preset.preamble_colors();
        let defined: BTreeSet<String> = re_defined
            .captures_iter(&preamble)
            .map(|c| c[1].to_string())
            .collect();
        for required_bg in [
            "tofuPrimaryBg",
            "tofuAccentBg",
            "tofuGainBg",
            "tofuLossBg",
            "tofuNeutralBg",
        ] {
            assert!(
                defined.contains(required_bg),
                "preset {preset:?} missing required color {required_bg} in preamble:\n{preamble}"
            );
        }
        for (archetype, tex) in &rendered_outputs {
            for cap in re_tofu_ident.captures_iter(tex) {
                let ident = &cap[1];
                if non_color_idents.contains(ident) || ident.starts_with("tofuLeg") {
                    continue;
                }
                assert!(
                    defined.contains(ident),
                    "archetype '{archetype}' references undefined color '{ident}' for preset {preset:?}"
                );
            }
        }
    }
}

#[test]
fn composite_figure_rejects_recursive_nested_composite_panels() {
    let nested = json!({
        "kind": "composite",
        "panels": [
            {
                "subcaption": "Inner composite",
                "spec": {
                    "kind": "composite",
                    "panels": [
                        {"subcaption": "A", "spec": {"kind": "bar", "categories": ["X"], "ylabel": "Y", "series": [{"name": "S", "values": [1.0]}]}},
                        {"subcaption": "B", "spec": {"kind": "bar", "categories": ["X"], "ylabel": "Y", "series": [{"name": "S", "values": [2.0]}]}}
                    ]
                }
            },
            {
                "subcaption": "Leaf bar",
                "spec": {"kind": "bar", "categories": ["X"], "ylabel": "Y", "series": [{"name": "S", "values": [3.0]}]}
            }
        ]
    });
    let err = render_figure_spec_json(&nested).unwrap_err();
    assert!(
        err.contains("composite"),
        "expected nested composite rejection error, got: {err}"
    );

    // Direct call to render_composite_tex must also reject nested composite panels.
    let parsed: CompositeFigureSpec = serde_json::from_value(nested).unwrap();
    let direct_err = render_composite_tex(&parsed).unwrap_err();
    assert!(
        direct_err.contains("composite"),
        "expected direct composite rejection error, got: {direct_err}"
    );
}

#[test]
fn house_style_covers_every_figure_kind_by_role() {
    for kind in FIGURE_KINDS {
        let spec = house_style_spec_for_kind(kind).unwrap_or_else(|e| panic!("{kind}: {e}"));
        assert!(!spec.margins_whitespace.is_empty(), "{kind}");
        assert!(!spec.text_amount_font_size.is_empty(), "{kind}");
        assert!(!spec.palette_style.is_empty(), "{kind}");
        assert!(!spec.layout.is_empty(), "{kind}");
        assert!(!spec.standalone_comprehension.is_empty(), "{kind}");
        for forb in [
            "large_prose_block",
            "caption_dependent_meaning",
            "narrow_panel",
            "top_aligned_panel",
            "cramped_panel",
        ] {
            assert!(
                spec.forbids.iter().any(|f| f == forb),
                "{kind} forbids: {:?}",
                spec.forbids
            );
        }
        let c = &spec.constraints;
        assert_eq!(c.role, spec.role);
        assert!(c.forbid_large_prose_blocks);
        assert!(c.forbid_caption_dependent_meaning);
        assert!(c.forbid_narrow_panels);
        assert!(c.forbid_top_aligned_panels);
        assert!(c.forbid_cramped_panels);
        assert!(c.min_font_pt > 0.0);
        assert!(c.standalone_without_caption);
        let json = serde_json::to_value(&spec).unwrap();
        let back: HouseStyleSpec = serde_json::from_value(json).unwrap();
        assert_eq!(back, spec);
    }
    assert!(house_style_spec_for_kind("not-a-kind").is_err());
}

#[test]
fn workshop_json_is_machine_readable_and_role_specific() {
    let doc = house_style_workshop_json();
    assert_eq!(doc["schema"], "tofu.paper.figure_house_style/v1");
    let roles = doc["roles"].as_array().unwrap();
    assert_eq!(roles.len(), 4);
    let hero = house_style_spec(FigureRole::ConceptHero);
    let chart = house_style_spec(FigureRole::ResultChart);
    assert_eq!(hero.constraints.max_panels_per_row, 1);
    assert!(chart.constraints.max_panels_per_row >= 2);
    assert!(
        hero.constraints.min_panel_width_fraction >= chart.constraints.min_panel_width_fraction
    );
    assert_eq!(figure_role_for_kind("bar"), Some(FigureRole::ResultChart));
    assert_eq!(
        figure_role_for_kind("concept_hero"),
        Some(FigureRole::ConceptHero)
    );
    assert_eq!(
        figure_role_for_kind("architecture_flow"),
        Some(FigureRole::MethodDiagram)
    );
    assert_eq!(figure_role_for_kind("bogus"), None);
}

#[test]
fn canonical_role_hints_map_exactly_and_legacy_kind_aliases_stay_compatible() {
    for (hint, expected) in [
        ("concept_hero", FigureRole::ConceptHero),
        ("method_diagram", FigureRole::MethodDiagram),
        ("result_chart", FigureRole::ResultChart),
        ("other", FigureRole::Other),
        ("  Method_Diagram  ", FigureRole::MethodDiagram),
        // Legacy figure-kind aliases remain accepted with the same mapping.
        ("illustrated_hero", FigureRole::ConceptHero),
        ("architecture_flow", FigureRole::MethodDiagram),
        ("bar", FigureRole::ResultChart),
        ("table", FigureRole::Other),
    ] {
        assert_eq!(
            figure_role_for_kind(hint),
            Some(expected),
            "role hint {hint:?}"
        );
    }
    assert_eq!(figure_role_for_kind("bogus"), None);
    assert_eq!(figure_role_for_kind(""), None);
}

#[test]
fn component_layout_places_centered_rows_and_rejects_forbidden_panels() {
    let comps = vec![
        FigureComponent {
            id: "a".into(),
            kind: "line".into(),
            width_fraction: Some(0.5),
            text: Some("Acc (%)".into()),
        },
        FigureComponent {
            id: "b".into(),
            kind: "bar".into(),
            width_fraction: Some(0.5),
            text: None,
        },
    ];
    let layout = plan_figure_components(FigureRole::ResultChart, &comps, Some(15.8)).unwrap();
    assert_eq!(layout.rows, 1);
    assert_eq!(layout.columns, 2);
    assert_eq!(layout.placements.len(), 2);
    assert_eq!(layout.placements[0].vertical_alignment, "center");
    assert!(
        (layout.placements[0].width_cm + layout.placements[1].width_cm + layout.gutter_cm - 15.8)
            .abs()
            < 1e-6
    );
    assert_eq!(
        layout.gutter_cm,
        house_style_constraints(FigureRole::ResultChart).min_panel_gutter_cm
    );

    let four = (0..4)
        .map(|i| FigureComponent {
            id: format!("p{i}"),
            kind: "line".into(),
            width_fraction: None,
            text: None,
        })
        .collect::<Vec<_>>();
    let grid = plan_figure_components(FigureRole::ResultChart, &four, None).unwrap();
    assert_eq!((grid.rows, grid.columns), (1, 4));
    for p in &grid.placements {
        assert!(
            p.width_fraction
                >= house_style_constraints(FigureRole::ResultChart).min_panel_width_fraction
        );
        assert_eq!(p.vertical_alignment, "center");
    }

    // Narrow panel, oversized prose block, unknown kind and empty layout are refused.
    let narrow = vec![FigureComponent {
        id: "a".into(),
        kind: "line".into(),
        width_fraction: Some(0.10),
        text: None,
    }];
    assert!(
        plan_figure_components(FigureRole::ResultChart, &narrow, None)
            .unwrap_err()
            .contains("narrow_panel")
    );
    let prose = vec![FigureComponent {
        id: "a".into(),
        kind: "line".into(),
        width_fraction: None,
        text: Some("x".repeat(400)),
    }];
    assert!(
        plan_figure_components(FigureRole::ResultChart, &prose, None)
            .unwrap_err()
            .contains("large_prose_block")
    );
    let unknown = vec![FigureComponent {
        id: "a".into(),
        kind: "bogus".into(),
        width_fraction: None,
        text: None,
    }];
    assert!(plan_figure_components(FigureRole::ResultChart, &unknown, None).is_err());
    assert!(plan_figure_components(FigureRole::ResultChart, &[], None).is_err());
}

#[test]
fn generate_figure_assets_emits_standalone_document_and_preamble() {
    let spec = json!({
        "kind": "line",
        "xlabel": "Context (K)",
        "ylabel": "Acc (%)",
        "series": [{"name": "Ours", "is_ours": true, "points": [{"x": 8, "y": 84.4}]}]
    });
    let asset =
        generate_figure_assets("line", &spec, Some(PalettePreset::OkabeIto), Some(9.0)).unwrap();
    assert_eq!(asset.kind, "line");
    assert_eq!(asset.palette, PalettePreset::OkabeIto);
    assert_eq!(asset.width_cm, 9.0);
    assert!(asset.tex.contains("\\begin{tikzpicture}"), "{}", asset.tex);
    assert!(asset
        .standalone_tex
        .contains("\\documentclass[border=5pt]{standalone}"));
    assert!(asset
        .standalone_tex
        .contains("\\definecolor{tofuPrimary}{HTML}{0072B2}"));
    assert!(asset.preamble.contains("pgfplots"));
    assert!(generate_figure_assets("bogus", &spec, None, None).is_err());
    assert!(generate_figure_assets("line", &json!({"kind": "line"}), None, None).is_err());
}

#[test]
fn t2i_hybrid_archetypes_emit_vector_overlays_and_extract_graphic_paths() {
    let hero_spec = json!({
        "kind": "illustrated_hero",
        "headline": "Selective KV Routing Under Long Contexts",
        "image_path": "figs/plates/hero_plate.png",
        "panel_label": "(a) Geometric Intuition",
        "callouts": [
            {"x": 0.25, "y": 0.7, "label": "Anchor Tokens", "direction": "left", "tone": "accent"},
            {"x": 0.78, "y": 0.35, "label": "Sparse Eviction", "direction": "right", "tone": "primary"}
        ],
        "mechanism_steps": [
            {"title": "Score", "subtitle": "$s_i = q^\\top k_i$", "role": "input"},
            {"title": "Route", "subtitle": "Top-$k$ sparse gate", "role": "novel"},
            {"title": "Attend", "subtitle": "Exact value gather", "role": "invariant"}
        ],
        "key_insight": "Preserves needle recall at 8x lower KV footprint"
    });
    let hero_tex = render_figure_spec_json(&hero_spec).unwrap();
    assert!(hero_tex.contains("\\includegraphics"));
    assert!(hero_tex.contains("figs/plates/hero_plate.png"));
    assert!(hero_tex.contains("Anchor Tokens"));
    assert!(hero_tex.contains("Sparse Eviction"));
    assert_eq!(
        extract_includegraphics_paths(&hero_tex),
        vec!["figs/plates/hero_plate.png".to_string()]
    );

    let contrast_spec = json!({
        "kind": "illustrated_contrast",
        "prior_title": "(a) Uniform Quantization",
        "prior_image_path": "figs/plates/prior_plate.png",
        "prior_verdict": "Outlier channels collapse precision",
        "ours_title": "(b) Decoupled Master Scale",
        "ours_image_path": "figs/plates/ours_plate.png",
        "ours_verdict": "Zero drift across 10k updates",
        "bridge_label": "Causal Fix"
    });
    let contrast_tex = render_figure_spec_json(&contrast_spec).unwrap();
    assert_eq!(
        extract_includegraphics_paths(&contrast_tex),
        vec![
            "figs/plates/prior_plate.png".to_string(),
            "figs/plates/ours_plate.png".to_string(),
        ]
    );

    let annotated_spec = json!({
        "kind": "annotated_graphic",
        "image_path": "figs/plates/mech.png",
        "title": "Rounding Threshold",
        "highlights": [{"x1": 0.1, "y1": 0.2, "x2": 0.6, "y2": 0.8, "label": "Stall Zone", "tone": "warn"}],
        "callouts": [{"x": 0.35, "y": 0.5, "label": "$|\\Delta w| < \\epsilon/2$", "direction": "up"}]
    });
    let annotated_tex = render_figure_spec_json(&annotated_spec).unwrap();
    assert!(annotated_tex.contains("figs/plates/mech.png"));
    assert!(annotated_tex.contains("Stall Zone"));
    assert_eq!(
        figure_role_for_kind("illustrated_hero"),
        Some(FigureRole::ConceptHero)
    );
    assert_eq!(
        figure_role_for_kind("illustrated_contrast"),
        Some(FigureRole::MethodDiagram)
    );
    assert_eq!(
        figure_role_for_kind("annotated_graphic"),
        Some(FigureRole::MethodDiagram)
    );

    let prompt = build_t2i_illustration_prompt(
        "sparse attention routing",
        "geometric token routing beams converging through a sparse prism",
        PalettePreset::OkabeIto,
        Some("isometric"),
    );
    assert!(prompt.contains("ZERO text"), "{prompt}");
    assert!(prompt.contains("#0072B2"), "{prompt}");
    assert!(prompt.contains("#FFFFFF"), "{prompt}");
}
