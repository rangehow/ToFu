//! Deck-level creative contract (`packages/tofu-media-studio/src`).

use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::common::{compact_ws, py_str_or_empty};

pub const LAYOUT_ARCHETYPES: [&str; 8] = [
    "full-bleed-hero",
    "split-editorial",
    "metric-focus",
    "diagram-flow",
    "comparison-field",
    "timeline-ribbon",
    "evidence-quote",
    "closing-resolve",
];

pub const NARRATIVE_ROLES: [&str; 7] = [
    "hook",
    "argument",
    "explanation",
    "evidence",
    "contrast",
    "progression",
    "resolution",
];

pub const VISUAL_MODALITIES: [&str; 12] = [
    "hero-image",
    "annotated-evidence",
    "native-chart",
    "native-diagram",
    "timeline",
    "comparison",
    "table",
    "quote",
    "code",
    "formula",
    "map",
    "minimal-type",
];

fn number_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?:\d[\d,.]*\s*%|\d+(?:\.\d+)?)").expect("valid regex"))
}

fn layout_modality(layout: &str) -> &'static str {
    match layout {
        "full-bleed-hero" => "hero-image",
        "split-editorial" => "annotated-evidence",
        "metric-focus" => "native-chart",
        "diagram-flow" => "native-diagram",
        "comparison-field" => "comparison",
        "timeline-ribbon" => "timeline",
        "evidence-quote" => "quote",
        "closing-resolve" => "minimal-type",
        _ => "annotated-evidence",
    }
}

fn pick_layout(page: &Map<String, Value>, index: usize, total: usize) -> &'static str {
    let ptype = {
        let s = py_str_or_empty(page.get("pageType"));
        if s.is_empty() {
            "content".to_owned()
        } else {
            s.to_lowercase()
        }
    };
    let blob = ["key_message", "purpose", "layout_hint", "content_notes"]
        .iter()
        .map(|k| py_str_or_empty(page.get(*k)))
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    if index == 0 || ptype == "cover" {
        return "full-bleed-hero";
    }
    if total > 0 && (index == total - 1 || ptype == "final") {
        return "closing-resolve";
    }
    if ["对比", "相比", "before", "after", "versus", " vs ", "差距"]
        .iter()
        .any(|k| blob.contains(k))
    {
        return "comparison-field";
    }
    if ["时间线", "阶段", "timeline", "roadmap"]
        .iter()
        .any(|k| blob.contains(k))
    {
        return "timeline-ribbon";
    }
    if number_re().is_match(&blob) {
        return "metric-focus";
    }
    if [
        "流程",
        "机制",
        "架构",
        "原理",
        "flow",
        "pipeline",
        "architecture",
    ]
    .iter()
    .any(|k| blob.contains(k))
    {
        return "diagram-flow";
    }
    if ["证据", "引用", "研究", "source", "quote"]
        .iter()
        .any(|k| blob.contains(k))
    {
        return "evidence-quote";
    }
    "split-editorial"
}

fn infer_role(page: &Map<String, Value>, index: usize, total: usize) -> &'static str {
    let ptype = {
        let s = py_str_or_empty(page.get("pageType"));
        if s.is_empty() {
            "content".to_owned()
        } else {
            s.to_lowercase()
        }
    };
    if index == 0 || ptype == "cover" {
        return "hook";
    }
    if total > 0 && (index == total - 1 || ptype == "final") {
        return "resolution";
    }
    match py_str_or_empty(page.get("layout_archetype")).as_str() {
        "metric-focus" | "evidence-quote" => "evidence",
        "diagram-flow" => "explanation",
        "comparison-field" => "contrast",
        "timeline-ribbon" => "progression",
        _ => "argument",
    }
}

fn asset_mode(modality: &str, page: &Map<String, Value>) -> &'static str {
    if matches!(
        modality,
        "native-chart"
            | "native-diagram"
            | "timeline"
            | "comparison"
            | "table"
            | "code"
            | "formula"
            | "map"
    ) {
        return "code";
    }
    if matches!(modality, "quote" | "minimal-type") {
        return "none";
    }
    if page.get("asset_mode").and_then(Value::as_str) == Some("provided") {
        return "provided";
    }
    if matches!(modality, "hero-image" | "annotated-evidence") {
        return "generate";
    }
    "none"
}

fn asset_prompt(title: &str, page: &Map<String, Value>, layout: &str) -> String {
    let supplied = compact_ws(&py_str_or_empty(page.get("asset_prompt")), 1200);
    if !supplied.is_empty() {
        return supplied;
    }
    let km = py_str_or_empty(page.get("key_message"));
    let purpose = py_str_or_empty(page.get("purpose"));
    let raw_msg = if !km.is_empty() {
        km
    } else if !purpose.is_empty() {
        purpose
    } else {
        title.to_owned()
    };
    let message = compact_ws(&raw_msg, usize::MAX);
    let full = format!(
        "Editorial hero illustration for a presentation about {title}. Visual idea: {message}. Composition: {layout}, strong single focal subject, generous negative space reserved for slide typography, cohesive restrained palette, premium publication art direction. No words, no letters, no numbers, no logos, no watermark, no UI card grid, no blue-purple gradient, no glassmorphism."
    );
    full.chars().take(1200).collect()
}

/// Shared `packages/tofu-media-studio/src` logic.
pub fn normalise_narrative_core(
    unit: &mut Map<String, Value>,
    allowed_roles: &[&str],
    fallback_role: &str,
    fallback_why: &str,
) {
    let raw_role = py_str_or_empty(unit.get("narrative_role"))
        .trim()
        .to_lowercase();
    let role = if allowed_roles.contains(&raw_role.as_str()) {
        raw_role
    } else if allowed_roles.contains(&fallback_role) {
        fallback_role.to_owned()
    } else {
        allowed_roles.first().copied().unwrap_or("").to_owned()
    };
    let why = compact_ws(&py_str_or_empty(unit.get("narrative_why")), 280);
    unit.insert("narrative_role".into(), Value::String(role));
    unit.insert(
        "narrative_why".into(),
        Value::String(if !why.is_empty() {
            why
        } else {
            compact_ws(fallback_why, 280)
        }),
    );
}

pub fn normalise_deck_plan(outline: &Value) -> Value {
    let mut out = outline.as_object().cloned().unwrap_or_default();
    let mut pages: Vec<Map<String, Value>> = out
        .get("pages")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(|p| p.as_object().cloned()).collect())
        .unwrap_or_default();
    let total = pages.len();
    let title = py_str_or_empty(out.get("title"));
    let scenario = py_str_or_empty(out.get("scenario"));

    // Snapshot key_message/purpose before mutation for neighbour continuity/handoff
    let orig_key_messages: Vec<String> = pages
        .iter()
        .map(|p| py_str_or_empty(p.get("key_message")))
        .collect();
    let orig_purposes: Vec<String> = pages
        .iter()
        .map(|p| py_str_or_empty(p.get("purpose")))
        .collect();

    let mut previous = String::new();
    for (index, page) in pages.iter_mut().enumerate() {
        let mut layout = py_str_or_empty(page.get("layout_archetype"))
            .trim()
            .to_lowercase();
        if !LAYOUT_ARCHETYPES.contains(&layout.as_str()) {
            layout = pick_layout(page, index, total).to_owned();
        }
        if layout == previous && !matches!(layout.as_str(), "full-bleed-hero" | "closing-resolve") {
            let alternates = [
                "split-editorial",
                "metric-focus",
                "diagram-flow",
                "comparison-field",
                "evidence-quote",
            ];
            if let Some(alt) = alternates.iter().find(|&&a| a != previous) {
                layout = (*alt).to_owned();
            }
        }
        page.insert("layout_archetype".into(), Value::String(layout.clone()));
        let inferred_role = infer_role(page, index, total);
        let km = py_str_or_empty(page.get("key_message"));
        let purpose = py_str_or_empty(page.get("purpose"));
        let msg_src = if !km.is_empty() { km } else { purpose };
        let message = compact_ws(&msg_src, usize::MAX);
        let fallback_why = if !message.is_empty() {
            format!("Advance the deck with this judgment: {message}")
        } else {
            "Advance the deck with one clear judgment.".to_owned()
        };
        normalise_narrative_core(page, &NARRATIVE_ROLES, inferred_role, &fallback_why);

        let density =
            if index % 3 == 0 || matches!(layout.as_str(), "full-bleed-hero" | "closing-resolve") {
                "breathing"
            } else if index % 3 == 1 {
                "dense"
            } else {
                "balanced"
            };
        page.insert("density".into(), Value::String(density.to_owned()));

        let mut modality = py_str_or_empty(page.get("visual_modality"))
            .trim()
            .to_lowercase();
        if !VISUAL_MODALITIES.contains(&modality.as_str()) {
            modality = layout_modality(&layout).to_owned();
        }
        let page_type = py_str_or_empty(page.get("pageType"));
        let is_research_scenario =
            matches!(scenario.as_str(), "academic-research" | "career-interview");
        let is_edge = index == 0 || (total > 0 && index == total - 1);
        let is_framing_type = matches!(page_type.as_str(), "cover" | "chapter" | "final");
        if is_research_scenario
            && !is_edge
            && !is_framing_type
            && matches!(modality.as_str(), "hero-image" | "annotated-evidence")
            && page.get("asset_mode").and_then(Value::as_str) != Some("provided")
        {
            modality = "native-diagram".to_owned();
        }
        page.insert("visual_modality".into(), Value::String(modality.clone()));

        let anchor = compact_ws(&py_str_or_empty(page.get("visual_anchor")), usize::MAX);
        let chosen_anchor = if !anchor.is_empty() {
            anchor
        } else if !message.is_empty() {
            message.clone()
        } else {
            title.clone()
        };
        page.insert(
            "visual_anchor".into(),
            Value::String(chosen_anchor.chars().take(280).collect()),
        );

        let mut handoff = compact_ws(&py_str_or_empty(page.get("handoff")), usize::MAX);
        if handoff.is_empty() && index + 1 < total {
            let next_p = &orig_purposes[index + 1];
            let next_km = &orig_key_messages[index + 1];
            handoff = if !next_p.is_empty() {
                next_p.clone()
            } else {
                next_km.clone()
            };
        }
        page.insert(
            "handoff".into(),
            Value::String(handoff.chars().take(280).collect()),
        );

        let mode = asset_mode(&modality, page);
        page.insert("asset_mode".into(), Value::String(mode.to_owned()));
        if mode == "generate" {
            let prompt = asset_prompt(&title, page, &layout);
            page.insert("asset_prompt".into(), Value::String(prompt));
            page.insert(
                "asset_semantic_target".into(),
                Value::String(message.chars().take(280).collect()),
            );
        }

        let prev_msg = if index > 0 {
            orig_key_messages[index - 1].clone()
        } else {
            String::new()
        };
        let next_msg = if index + 1 < total {
            orig_key_messages[index + 1].clone()
        } else {
            String::new()
        };
        page.insert(
            "continuity".into(),
            json!({
                "previous_message": prev_msg,
                "next_message": next_msg,
            }),
        );
        previous = layout;
    }

    out.insert(
        "pages".into(),
        Value::Array(pages.into_iter().map(Value::Object).collect()),
    );
    let motif = py_str_or_empty(out.get("visual_motif")).trim().to_owned();
    out.insert(
        "visual_motif".into(),
        Value::String(if !motif.is_empty() {
            motif
        } else {
            "Use one recurring accent rule and one subject crop language across the deck; vary spatial composition, not the identity system.".to_owned()
        }),
    );
    Value::Object(out)
}

pub fn page_packet(brief: &Value, page_index: usize, total: usize, deck_title: &str) -> String {
    let empty = Map::new();
    let continuity = brief
        .get("continuity")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let role = {
        let s = py_str_or_empty(brief.get("narrative_role"));
        if s.is_empty() {
            "argument".to_owned()
        } else {
            s
        }
    };
    let why = py_str_or_empty(brief.get("narrative_why"));
    let layout = {
        let s = py_str_or_empty(brief.get("layout_archetype"));
        if s.is_empty() {
            "split-editorial".to_owned()
        } else {
            s
        }
    };
    let modality = {
        let s = py_str_or_empty(brief.get("visual_modality"));
        if s.is_empty() {
            "annotated-evidence".to_owned()
        } else {
            s
        }
    };
    let density = {
        let s = py_str_or_empty(brief.get("density"));
        if s.is_empty() {
            "balanced".to_owned()
        } else {
            s
        }
    };
    let prev_msg = {
        let s = py_str_or_empty(continuity.get("previous_message"));
        if s.is_empty() {
            "(opening)".to_owned()
        } else {
            s
        }
    };
    let next_msg = {
        let s = py_str_or_empty(continuity.get("next_message"));
        if s.is_empty() {
            "(ending)".to_owned()
        } else {
            s
        }
    };
    format!(
        "## Mandatory deck storyboard packet\n\
        - deck: {deck_title}\n\
        - narrative role: {role}\n\
        - why this page exists: {why}\n\
        - layout archetype: {layout}\n\
        - visual modality: {modality}\n\
        - density: {density}\n\
        - previous page message: {prev_msg}\n\
        - next page message: {next_msg}\n\
        - page position: {}/{total}\n\
        - Use a shared alignment axis and restrained recurring chrome, but do not turn the page into a card wall. Honour the named archetype.\n\
        - Establish one dominant visual mass occupying roughly 35–65% of the canvas on non-table pages. Repeated peers must share exact baselines, heights and gaps; avoid manually eyeballed coordinates.\n\
        - Prefer semantic process/timeline components for sequences. If a chevron is necessary, declare adjustments: [25000]; every arrow endpoint must terminate on the named target, never float nearby.\n\
        - Continuity comes from the shared theme, alignment axis and title position, not from ornaments: no decorative swooshes, curves or arrows that cross the page, and no abstract shapes that stand for data the page does not have.\n\
        - This page must advance the neighbouring messages; do not restate the narration or duplicate the previous layout.\n",
        page_index + 1
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalise_narrative_core_and_deck_plan_dedup_layouts_and_wire_continuity() {
        let mut unit = Map::new();
        unit.insert("narrative_role".into(), json!("INVALID"));
        unit.insert("narrative_why".into(), json!("   "));
        normalise_narrative_core(
            &mut unit,
            &NARRATIVE_ROLES,
            "evidence",
            "Prove   recall  gain",
        );
        assert_eq!(unit["narrative_role"], json!("evidence"));
        assert_eq!(unit["narrative_why"], json!("Prove recall gain"));

        let outline = json!({
            "title": "Sparse Attention Study",
            "scenario": "academic-research",
            "pages": [
                {"pageType": "cover", "key_message": "Opening claim"},
                {"pageType": "content", "key_message": "First result", "layout_archetype": "split-editorial", "visual_modality": "hero-image"},
                {"pageType": "content", "key_message": "Second result", "layout_archetype": "split-editorial", "visual_modality": "native-chart"},
                {"pageType": "final", "key_message": "Closing verdict"}
            ]
        });
        let plan = normalise_deck_plan(&outline);
        let pages = plan["pages"].as_array().expect("pages");
        assert_eq!(pages.len(), 4);
        assert_eq!(pages[0]["layout_archetype"], json!("full-bleed-hero"));
        assert_eq!(pages[3]["layout_archetype"], json!("closing-resolve"));
        // Consecutive duplicate content layout is broken automatically.
        assert_ne!(pages[1]["layout_archetype"], pages[2]["layout_archetype"]);
        // Academic research content slide demotes unprovided hero-image to native-diagram.
        assert_eq!(pages[1]["visual_modality"], json!("native-diagram"));
        // Continuity links neighbouring key_messages.
        assert_eq!(
            pages[1]["continuity"]["previous_message"],
            json!("Opening claim")
        );
        assert_eq!(
            pages[1]["continuity"]["next_message"],
            json!("Second result")
        );

        let packet = page_packet(&pages[0], 0, 4, "Sparse Attention Study");
        assert!(
            packet.contains("- deck: Sparse Attention Study"),
            "{packet}"
        );
        assert!(
            packet.contains("- previous page message: (opening)"),
            "{packet}"
        );
        assert!(
            packet.contains("- next page message: First result"),
            "{packet}"
        );
        assert!(packet.contains("- page position: 1/4"), "{packet}");
    }
}
