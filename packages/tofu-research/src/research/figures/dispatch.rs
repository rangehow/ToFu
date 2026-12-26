//! Archetype catalog, JSON templates, and top-level figure spec dispatcher.

use serde_json::Value;

use super::{
    render_annotated_graphic_tex, render_architecture_flow_tex, render_bar_chart_tex,
    render_composite_tex, render_heatmap_tex, render_illustrated_contrast_tex,
    render_illustrated_hero_tex, render_line_chart_tex, render_multipanel_line_tex,
    render_paradigm_contrast_tex, render_pareto_plot_tex, render_qualitative_case_tex,
    render_radar_chart_tex, render_stacked_bar_tex, render_staged_pipeline_tex,
    render_worked_example_tex, AnnotatedGraphicSpec, ArchitectureFlowSpec, BarChartSpec,
    CompositeFigureSpec, HeatmapSpec, IllustratedContrastSpec, IllustratedHeroSpec, LineChartSpec,
    MultiPanelSpec, ParadigmContrastSpec, ParetoPlotSpec, QualitativeCaseSpec, RadarChartSpec,
    StackedBarSpec, StagedPipelineSpec, WorkedExampleSpec,
};

/// Supported figure archetype kinds accepted by `render_figure_spec_json`.
pub const FIGURE_KINDS: &[&str] = &[
    "line",
    "bar",
    "stacked_bar",
    "pareto",
    "multipanel",
    "heatmap",
    "radar",
    "concept_hero",
    "illustrated_hero",
    "illustrated_contrast",
    "annotated_graphic",
    "paradigm_contrast",
    "staged_pipeline",
    "architecture_flow",
    "qualitative_case",
    "composite",
];

/// Compact 1-line JSON template for each figure archetype (returned in tool errors
/// and docs so even weak/fast models nail the exact schema in 1 shot!).
pub fn figure_spec_template(kind: &str) -> &'static str {
    match kind {
        "line" | "scaling" | "curve" => {
            r#"{"kind":"line","xlabel":"Context (K)","ylabel":"Acc (%)","log_x":true,"reference_line":["Full-KV",84.8],"series":[{"name":"Ours","is_ours":true,"points":[{"x":8,"y":84.4,"err":0.5}]}]}"#
        }
        "bar" | "ablation" => {
            r#"{"kind":"bar","categories":["Full","w/o X"],"ylabel":"Score (%)","ymin":50,"show_values":true,"reference_line":["Oracle",85.4],"series":[{"name":"32K","is_ours":true,"values":[{"y":84.2,"err":0.5},{"y":75.8,"err":0.8}]}]}"#
        }
        "stacked_bar" | "breakdown" => {
            r#"{"kind":"stacked_bar","categories":["Base","Ours"],"ylabel":"Latency (ms)","show_totals":true,"components":[{"name":"KV Load","values":[24.0,4.1]},{"name":"Attn","values":[11.5,4.3]}]}"#
        }
        "pareto" | "tradeoff" => {
            r#"{"kind":"pareto","xlabel":"Latency (ms)","ylabel":"Acc (%)","lower_cost_better":true,"higher_score_better":true,"points":[{"label":"Ours","cost":14.2,"score":82.1,"is_ours":true}]}"#
        }
        "multipanel" | "groupplot" => {
            r#"{"kind":"multipanel","panels":[{"title":"Task A","xlabel":"Budget","ylabel":"F1","series":[{"name":"Ours","is_ours":true,"points":[{"x":12.5,"y":82.1}]}]}]}"#
        }
        "heatmap" | "matrix" => {
            r#"{"kind":"heatmap","title":"Sensitivity","row_labels":["r=16","r=32"],"col_labels":["B=256","B=512"],"values":[[78.6,80.2],[82.1,82.4]],"highlight_row":1,"show_colorbar":true}"#
        }
        "radar" | "spider" => {
            r#"{"kind":"radar","axes":["QA","Code","NIAH","Speed"],"max_val":100,"series":[{"name":"Ours","is_ours":true,"values":[82,77,98,91]}]}"#
        }
        "concept_hero" | "worked_example" | "hero_example" => {
            r#"{"kind":"concept_hero","concrete_example":"A café remaking a spilled oat latte","hero_visual_asset":"figures/assets/hero.png","stages":[{"short_label":"Order slip","role":"input"},{"short_label":"Steam milk","role":"process"},{"short_label":"Pour espresso","role":"process"},{"short_label":"Oat latte","role":"output"}]}"#
        }
        "illustrated_hero" => {
            r#"{"kind":"illustrated_hero","headline":"Intuitive mechanism overview","image_path":"figures/assets/hero_plate.png","callouts":[{"label":"Bottleneck","x":0.28,"y":0.78,"target_x":0.42,"target_y":0.52,"tone":"failure"}],"mechanism_steps":[{"title":"Step 1","role":"input"},{"title":"Core Fix","role":"novel"},{"title":"Result","role":"output"}],"key_insight":"One crisp sentence connecting visual metaphor to mathematical invariant."}"#
        }
        "illustrated_contrast" => {
            r#"{"kind":"illustrated_contrast","prior_title":"(a) Prior Paradigm","prior_image_path":"figures/assets/prior_plate.png","prior_verdict":"Loses critical signal","ours_title":"(b) Proposed Mechanism","ours_image_path":"figures/assets/ours_plate.png","ours_verdict":"Preserves exact invariant","bridge_label":"Key Fix","takeaway":"Side-by-side intuition."}"#
        }
        "annotated_graphic" => {
            r#"{"kind":"annotated_graphic","title":"Mechanism Plate","image_path":"figures/assets/plate.png","callouts":[{"label":"Region A ($\\Delta > 0$)","x":0.22,"y":0.82,"target_x":0.35,"target_y":0.55,"tone":"primary"}],"highlights":[{"x1":0.30,"y1":0.40,"x2":0.65,"y2":0.72,"label":"Active Zone","tone":"accent"}]}"#
        }
        "paradigm_contrast" | "contrast" => {
            r#"{"kind":"paradigm_contrast","prior_title":"(a) Prior","prior_steps":[{"title":"Step 1","subtitle":"Detail","role":"input"},{"title":"Drop","role":"failure"}],"failure_callout":"Breaks invariant","ours_title":"(b) Ours","ours_steps":[{"title":"Step 1","role":"input"},{"title":"Fold","role":"invariant"}],"invariant_callout":"Exact guarantee"}"#
        }
        "staged_pipeline" | "pipeline" => {
            r#"{"kind":"staged_pipeline","stages":[{"stage_name":"Stage 1","blocks":[{"title":"Block A","subtitle":"$O(d)$","role":"novel"}],"edge_label":"out"}],"show_legend":true}"#
        }
        "architecture_flow" | "architecture" | "multibranch" => {
            r#"{"kind":"architecture_flow","input":{"title":"Input $X$","role":"input"},"branches":[{"name":"Branch 1","blocks":[{"title":"Op","role":"novel"}],"edge_label":"global"}],"fusion_op":"$\\oplus$","fusion_label":"Merge","output":{"title":"Output","role":"output"},"show_legend":true}"#
        }
        "qualitative_case" | "case_study" => {
            r#"{"kind":"qualitative_case","prompt_header":"Query","prompt_body":"...","baseline_title":"(a) Baseline","baseline_body":"...","baseline_verdict":"Fail","ours_title":"(b) Ours","ours_body":"...","ours_verdict":"Exact"}"#
        }
        "composite" => {
            r#"{"kind":"composite","panels":[{"subcaption":"Paradigm.","width_fraction":0.52,"spec":{"kind":"paradigm_contrast",...}},{"subcaption":"Scaling.","width_fraction":0.44,"spec":{"kind":"line",...}}]}"#
        }
        _ => {
            r#"{"kind":"concept_hero|paradigm_contrast|staged_pipeline|architecture_flow|composite|line|bar|stacked_bar|pareto|multipanel|heatmap|radar|qualitative_case", ...}"#
        }
    }
}

pub const TABLE_SPEC_TEMPLATE: &str = r#"{"caption":"Main results.","label":"tab:main","wide":true,"column_groups":[{"title":"Quality","span":2}],"columns":[{"name":"QA","higher_is_better":true,"decimals":1},{"name":"Latency","higher_is_better":false,"decimals":1}],"rows":[{"method":"Oracle","is_oracle":true,"cells":[84.8,41.8]},{"method":"SnapKV","citation":"li2024","rule_before":true,"cells":[{"value":63.4,"std":1.5},21.4]},{"method":"Ours","is_ours":true,"rule_before":true,"cells":[{"value":82.1,"std":0.8,"delta":18.7},14.2]}]}"#;

pub const ALGORITHM_SPEC_TEMPLATE: &str = r#"{"title":"Method Name","label":"alg:method","inputs":["Input X"],"outputs":["Output Y"],"steps":[{"kind":"for","text":"chunk $c$","comment":"$O(d)$"},{"kind":"stmt","text":"Update basis"},{"kind":"endfor","text":""},{"kind":"return","text":"$Y$"}],"complexity":"$O(dr)$"}"#;

/// Dispatch a typed JSON figure spec to its deterministic pure-vector TikZ/pgfplots renderer.
pub fn render_figure_spec_json(spec: &Value) -> Result<String, String> {
    render_figure_spec_json_inner(spec, true)
}

pub(super) fn render_figure_spec_json_inner(
    spec: &Value,
    allow_composite: bool,
) -> Result<String, String> {
    let kind = spec["kind"]
        .as_str()
        .ok_or_else(|| "figure spec missing 'kind'".to_string())?;
    let with_hint = |e: serde_json::Error| {
        format!(
            "invalid {kind} spec: {e}. Expected template: {}",
            figure_spec_template(kind)
        )
    };
    match kind {
        "line" | "scaling" | "curve" => {
            let parsed: LineChartSpec = serde_json::from_value(spec.clone()).map_err(with_hint)?;
            Ok(render_line_chart_tex(&parsed))
        }
        "bar" | "ablation" => {
            let parsed: BarChartSpec = serde_json::from_value(spec.clone()).map_err(with_hint)?;
            Ok(render_bar_chart_tex(&parsed))
        }
        "stacked_bar" | "breakdown" => {
            let parsed: StackedBarSpec = serde_json::from_value(spec.clone()).map_err(with_hint)?;
            Ok(render_stacked_bar_tex(&parsed))
        }
        "pareto" | "tradeoff" => {
            let parsed: ParetoPlotSpec = serde_json::from_value(spec.clone()).map_err(with_hint)?;
            Ok(render_pareto_plot_tex(&parsed))
        }
        "multipanel" | "groupplot" => {
            let parsed: MultiPanelSpec = serde_json::from_value(spec.clone()).map_err(with_hint)?;
            Ok(render_multipanel_line_tex(&parsed))
        }
        "heatmap" | "matrix" => {
            let parsed: HeatmapSpec = serde_json::from_value(spec.clone()).map_err(with_hint)?;
            Ok(render_heatmap_tex(&parsed))
        }
        "radar" | "spider" => {
            let parsed: RadarChartSpec = serde_json::from_value(spec.clone()).map_err(with_hint)?;
            Ok(render_radar_chart_tex(&parsed))
        }
        "concept_hero" | "worked_example" | "hero_example" => {
            let parsed: WorkedExampleSpec =
                serde_json::from_value(spec.clone()).map_err(with_hint)?;
            render_worked_example_tex(&parsed)
        }
        "illustrated_hero" => {
            let parsed: IllustratedHeroSpec =
                serde_json::from_value(spec.clone()).map_err(with_hint)?;
            render_illustrated_hero_tex(&parsed)
        }
        "illustrated_contrast" => {
            let parsed: IllustratedContrastSpec =
                serde_json::from_value(spec.clone()).map_err(with_hint)?;
            render_illustrated_contrast_tex(&parsed)
        }
        "annotated_graphic" => {
            let parsed: AnnotatedGraphicSpec =
                serde_json::from_value(spec.clone()).map_err(with_hint)?;
            render_annotated_graphic_tex(&parsed)
        }
        "paradigm_contrast" | "contrast" => {
            let parsed: ParadigmContrastSpec =
                serde_json::from_value(spec.clone()).map_err(with_hint)?;
            Ok(render_paradigm_contrast_tex(&parsed))
        }
        "staged_pipeline" | "pipeline" => {
            let parsed: StagedPipelineSpec =
                serde_json::from_value(spec.clone()).map_err(with_hint)?;
            Ok(render_staged_pipeline_tex(&parsed))
        }
        "architecture_flow" | "architecture" | "multibranch" => {
            let parsed: ArchitectureFlowSpec =
                serde_json::from_value(spec.clone()).map_err(with_hint)?;
            Ok(render_architecture_flow_tex(&parsed))
        }
        "qualitative_case" | "case_study" => {
            let parsed: QualitativeCaseSpec =
                serde_json::from_value(spec.clone()).map_err(with_hint)?;
            Ok(render_qualitative_case_tex(&parsed))
        }
        "composite" => {
            if !allow_composite {
                return Err(
                    "composite figure panels cannot recursively nest kind 'composite'".to_string(),
                );
            }
            let parsed: CompositeFigureSpec =
                serde_json::from_value(spec.clone()).map_err(with_hint)?;
            render_composite_tex(&parsed)
        }
        other => Err(format!(
            "unsupported figure kind: {other}; expected one of: {}",
            FIGURE_KINDS.join(", ")
        )),
    }
}
