use crate::common::{compact_ws, fmt_g, py_round_i64, py_str, py_str_or_empty};
use regex::Regex;
use serde_json::{json, Map, Value};
use std::sync::OnceLock;

use super::shot_recipes::{find_recipe, normalise_shot_contract};

pub const NARRATIVE_ROLES: &[&str] = &[
    "hook",
    "problem",
    "mechanism",
    "evidence",
    "comparison",
    "implication",
    "cta",
    "credits",
];

fn number_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?:\d[\d,.]*\s*%|\d+(?:\.\d+)?)").expect("valid regex"))
}

fn renderer_candidates(modality: &str) -> Option<&'static [&'static str]> {
    match modality {
        "generated-still" => Some(&["hyperframes"]),
        "stock-video" => Some(&["hyperframes", "remotion"]),
        "stock-gif" => Some(&["hyperframes", "remotion"]),
        "web-capture" => Some(&["hyperframes", "remotion"]),
        "native-data" => Some(&["hyperframes", "motion-canvas", "manim"]),
        "native-diagram" => Some(&["hyperframes", "motion-canvas", "manim"]),
        "kinetic-type" => Some(&["hyperframes", "motion-canvas"]),
        "hybrid" => Some(&["hyperframes", "remotion", "motion-canvas"]),
        _ => None,
    }
}

fn scene_text(scene: &Value) -> String {
    ["text", "on_screen", "visual"]
        .iter()
        .map(|k| py_str_or_empty(scene.get(*k)))
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn infer_role(scene: &Value, index: usize, total: usize) -> &'static str {
    let visual = py_str_or_empty(scene.get("visual"))
        .trim()
        .to_ascii_lowercase();
    if visual == "sources" || scene.get("spoken").and_then(Value::as_bool) == Some(false) {
        return "credits";
    }
    if index <= 1 {
        return "hook";
    }
    if index >= total {
        return "cta";
    }
    let blob = scene_text(scene);
    if [
        "对比", "相比", "versus", " vs ", "before", "after", "提升", "下降", "差距",
    ]
    .iter()
    .any(|k| blob.contains(k))
    {
        return "comparison";
    }
    if [
        "问题",
        "痛点",
        "瓶颈",
        "困境",
        "risk",
        "problem",
        "challenge",
        "too slow",
    ]
    .iter()
    .any(|k| blob.contains(k))
    {
        return "problem";
    }
    if number_re().is_match(&blob)
        || ["数据", "实验", "结果", "benchmark", "metric", "evidence"]
            .iter()
            .any(|k| blob.contains(k))
    {
        return "evidence";
    }
    if [
        "原理",
        "机制",
        "流程",
        "如何",
        "how ",
        "pipeline",
        "architecture",
        "decode",
    ]
    .iter()
    .any(|k| blob.contains(k))
    {
        return "mechanism";
    }
    "implication"
}

fn default_why(role: &str) -> &'static str {
    match role {
        "hook" => "Earn attention by stating the value or surprise immediately.",
        "problem" => "Make the concrete tension visible before explaining it.",
        "mechanism" => "Turn the causal explanation into a spatial sequence.",
        "evidence" => "Ground the claim in one legible, truthful proof point.",
        "comparison" => "Make the relevant delta readable on a shared baseline.",
        "implication" => "Translate the mechanism into a consequence people care about.",
        "cta" => "Resolve the story into one memorable takeaway and clean hold.",
        "credits" => "Credit the evidence without competing with the ending.",
        _ => "Advance the film with one clear visual idea.",
    }
}

fn normalise_narrative_core(obj: &mut Map<String, Value>, fallback_role: &str, fallback_why: &str) {
    let cur = py_str_or_empty(obj.get("narrative_role"))
        .trim()
        .to_ascii_lowercase();
    let role = if NARRATIVE_ROLES.contains(&cur.as_str()) {
        cur
    } else if NARRATIVE_ROLES.contains(&fallback_role) {
        fallback_role.to_string()
    } else {
        NARRATIVE_ROLES[0].to_string()
    };
    let why = compact_ws(&py_str_or_empty(obj.get("narrative_why")), 280);
    obj.insert("narrative_role".to_string(), Value::String(role));
    obj.insert(
        "narrative_why".to_string(),
        Value::String(if !why.is_empty() {
            why
        } else {
            compact_ws(fallback_why, 280)
        }),
    );
}

pub fn normalise_scene_plan(
    scene_in: &Value,
    index: usize,
    total: usize,
    previous_blueprint: &str,
    previous_motion_family: &str,
) -> Value {
    let mut scene = scene_in.clone();
    let raw_role = py_str_or_empty(scene.get("narrative_role"))
        .trim()
        .to_ascii_lowercase();
    let role = if NARRATIVE_ROLES.contains(&raw_role.as_str()) {
        raw_role
    } else {
        infer_role(&scene, index, total).to_string()
    };
    if let Some(obj) = scene.as_object_mut() {
        normalise_narrative_core(obj, &role, default_why(&role));
    }
    let eff_role = py_str_or_empty(scene.get("narrative_role"));
    let role_final = if eff_role.is_empty() {
        &role
    } else {
        &eff_role
    };
    scene = normalise_shot_contract(
        &scene,
        role_final,
        index as i64,
        previous_blueprint,
        previous_motion_family,
    );
    let blueprint = py_str_or_empty(scene.get("shot_recipe"));
    let raw_trans = py_str_or_empty(scene.get("transition_in"))
        .trim()
        .to_ascii_lowercase();
    let transition = if index <= 1 {
        "cold-open".to_string()
    } else if matches!(
        raw_trans.as_str(),
        "cut" | "match-cut" | "push" | "wipe" | "dissolve"
    ) {
        raw_trans
    } else if role_final == "mechanism" || role_final == "comparison" {
        "match-cut".to_string()
    } else {
        "cut".to_string()
    };
    let sig_raw = py_str_or_empty(scene.get("signature_move"))
        .trim()
        .to_string();
    let sig = if !sig_raw.is_empty() {
        sig_raw
    } else {
        find_recipe(&blueprint)
            .map(|r| r.rule.to_string())
            .unwrap_or_default()
    };
    let raw_mod = py_str_or_empty(scene.get("visual_modality"))
        .trim()
        .to_ascii_lowercase();
    let modality = if renderer_candidates(&raw_mod).is_some() {
        raw_mod
    } else if role_final == "credits" {
        "kinetic-type".to_string()
    } else {
        "generated-still".to_string()
    };
    let cands = renderer_candidates(&modality).unwrap_or(&["hyperframes"]);
    if let Some(obj) = scene.as_object_mut() {
        obj.insert("blueprint".to_string(), Value::String(blueprint));
        obj.insert("transition_in".to_string(), Value::String(transition));
        obj.insert("signature_move".to_string(), Value::String(sig));
        obj.insert("visual_modality".to_string(), Value::String(modality));
        obj.insert("renderer_candidates".to_string(), json!(cands));
        obj.insert("preferred_renderer".to_string(), json!(cands[0]));
    }
    scene
}

pub fn normalise_film_plan(scenes: &[Value]) -> Vec<Value> {
    let total = scenes.len();
    let mut out = Vec::with_capacity(total);
    let mut prev_bp = String::new();
    let mut prev_fam = String::new();
    for (idx_zero, scene) in scenes.iter().enumerate() {
        let updated = normalise_scene_plan(scene, idx_zero + 1, total, &prev_bp, &prev_fam);
        prev_bp = py_str_or_empty(updated.get("shot_recipe"));
        prev_fam = py_str_or_empty(updated.get("motion_family"));
        out.push(updated);
    }
    out
}

fn or_str(v: Option<&Value>, fallback: &str) -> String {
    match v {
        None | Some(Value::Null) => fallback.to_string(),
        Some(Value::String(s)) if s.is_empty() => fallback.to_string(),
        Some(Value::Bool(false)) => fallback.to_string(),
        Some(Value::Number(n)) if n.as_f64() == Some(0.0) => fallback.to_string(),
        Some(other) => py_str(other),
    }
}

pub fn frame_packet(scene: &Value, reference_body: Option<&str>) -> String {
    let bp_raw = py_str_or_empty(scene.get("shot_recipe"));
    let blueprint = if bp_raw.is_empty() {
        py_str_or_empty(scene.get("blueprint"))
    } else {
        bp_raw
    };
    let spec_rule = find_recipe(&blueprint).map(|r| r.rule).unwrap_or("");
    let qa_labels: String = scene
        .get("qa_progresses")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_f64)
                .map(|p| format!("{}%", py_round_i64(p * 100.0)))
                .collect::<Vec<_>>()
                .join(" / ")
        })
        .unwrap_or_default();
    let duration_text = scene
        .get("recommended_duration_s")
        .and_then(Value::as_array)
        .filter(|a| a.len() == 2)
        .and_then(|a| Some((a[0].as_f64()?, a[1].as_f64()?)))
        .map(|(a, b)| format!("{}–{}s", fmt_g(a), fmt_g(b)))
        .unwrap_or_else(|| "unspecified".to_string());
    let cands_joined: String = scene
        .get("renderer_candidates")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
        .map(|a| a.iter().map(py_str).collect::<Vec<_>>().join(" / "))
        .unwrap_or_else(|| "hyperframes".to_string());
    let sig_move = {
        let s = py_str_or_empty(scene.get("signature_move"));
        if s.is_empty() {
            spec_rule.to_string()
        } else {
            s
        }
    };

    let mut lines = vec![
        "## Mandatory frame packet / shot recipe (film plan — do not replace it)".to_string(),
        format!(
            "- narrative role: {}",
            or_str(scene.get("narrative_role"), "unspecified")
        ),
        format!(
            "- why this frame exists: {}",
            py_str_or_empty(scene.get("narrative_why"))
        ),
        format!(
            "- shot recipe: {}",
            if blueprint.is_empty() {
                "credits-card / no animation recipe"
            } else {
                &blueprint
            }
        ),
        format!(
            "- motion family: {}",
            or_str(scene.get("motion_family"), "unspecified")
        ),
        format!(
            "- visual modality: {}",
            or_str(scene.get("visual_modality"), "generated-still")
        ),
        format!(
            "- renderer candidates: {cands_joined}; current adapter: {}",
            or_str(scene.get("preferred_renderer"), "hyperframes")
        ),
        format!("- planned energy: {}/5", or_str(scene.get("shot_energy"), "1")),
        format!("- recipe duration range: {duration_text}; actual duration still wins"),
        format!("- phases: {}", or_str(scene.get("recipe_phases"), "1")),
        format!("- minimum resolved hold: {}s", or_str(scene.get("hold_s"), "0")),
        format!(
            "- QA anchors: {}",
            if qa_labels.is_empty() {
                "start / midpoint / resolved state"
            } else {
                &qa_labels
            }
        ),
        format!(
            "- transition in: {}",
            or_str(scene.get("transition_in"), "cut")
        ),
        format!(
            "- transition overlap: {}s; outgoing visual handle: {}s",
            or_str(scene.get("transition_in_duration_s"), "0"),
            or_str(scene.get("outgoing_handle_s"), "0")
        ),
        format!(
            "- program/render duration: {}s / {}s",
            or_str(scene.get("content_duration_s"), "unspecified"),
            or_str(scene.get("render_duration_s"), "unspecified")
        ),
        "- outgoing-handle rule: finish every narrative/action animation by program end (content_duration_s), then preserve the exact resolved state through render end. The handle is transition media, never extra story time.".to_string(),
        format!("- signature move: {sig_move}"),
        "- composition rule: create 2–4 focal points with one dominant anchor; fill the frame deliberately and keep captions out of the content zone.".to_string(),
        "- motion rule: stage a readable start, meaningful midpoint and settled end; do not animate every element with the same ease or direction.".to_string(),
    ];

    let constraints: Vec<String> = scene
        .get("recipe_constraints")
        .and_then(Value::as_array)
        .map(|a| a.iter().map(py_str).filter(|s| !s.is_empty()).collect())
        .unwrap_or_default();
    if !constraints.is_empty() {
        lines.push("- recipe acceptance constraints:".to_string());
        for c in constraints {
            lines.push(format!("  - {c}"));
        }
    }

    let media_queries: Vec<&Value> = scene
        .get("media_queries")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter(|i| i.is_object()).collect())
        .unwrap_or_default();
    if !media_queries.is_empty() {
        lines.push(
            "- real-media retrieval intents (never replace with a semantically unrelated decorative image):"
                .to_string(),
        );
        for item in media_queries.into_iter().take(4) {
            let kind = item
                .get("kind")
                .map(py_str)
                .unwrap_or_else(|| "None".to_string());
            let query = item
                .get("query")
                .map(py_str)
                .unwrap_or_else(|| "None".to_string());
            let target = item
                .get("semantic_target")
                .map(py_str)
                .unwrap_or_else(|| "None".to_string());
            lines.push(format!("  - {kind}: {query} — must show {target}"));
        }
    }

    if let Some(body) = reference_body {
        if !body.is_empty()
            && !body.starts_with("No craft reference")
            && !body.starts_with("The craft corpus is not available")
        {
            lines.push(String::new());
            lines
                .push("### Full cited blueprint (adapt its choreography to this beat)".to_string());
            lines.push(body.to_string());
        }
    }
    format!("{}\n", lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalise_film_plan_and_frame_packet_assign_roles_transitions_and_avoid_adjacent_repeats() {
        let scenes = vec![
            json!({"id": "s1", "text": "性能提升 50%", "on_screen": "+50%"}),
            json!({"id": "s2", "text": "原来流程太繁琐", "on_screen": "流程复杂"}),
            json!({"id": "s3", "text": "立即开始体验", "on_screen": "立即体验"}),
            json!({"id": "s4", "text": "Sources: example.com", "visual": "sources", "spoken": false}),
        ];
        let plan = normalise_film_plan(&scenes);
        assert_eq!(plan.len(), 4);
        assert_eq!(plan[0]["narrative_role"], json!("hook"));
        assert_eq!(plan[0]["transition_in"], json!("cold-open"));
        assert_eq!(plan[3]["narrative_role"], json!("credits"));
        assert_ne!(plan[0]["motion_family"], plan[1]["motion_family"]);

        let packet = frame_packet(&plan[0], Some("Blueprint choreography step 1"));
        assert!(packet.contains("narrative role: hook"), "{packet}");
        assert!(packet.contains("Full cited blueprint"), "{packet}");
        // Unavailable craft corpus sentinel is filtered out of packet.
        let omitted = frame_packet(&plan[0], Some("No craft reference found"));
        assert!(!omitted.contains("Full cited blueprint"), "{omitted}");
    }
}
