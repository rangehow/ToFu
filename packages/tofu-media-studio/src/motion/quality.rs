use crate::common::{py_round, py_str, py_str_or_empty};
use regex::Regex;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::Path;
use std::sync::OnceLock;

use super::assets::extract_local_refs;

pub const GRAPHIC_EXTENSIONS: &[&str] = &[
    ".png", ".jpg", ".jpeg", ".webp", ".avif", ".gif", ".svg", ".mp4", ".webm",
];

const GRADE_ORDER: &[&str] = &["template", "authored_bare", "authored_rich"];

fn svg_block_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?is)<svg\b[^>]*>(.*?)</svg\s*>").expect("valid regex"))
}

fn svg_paint_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)<\s*(path|circle|rect|line|polyline|polygon|ellipse|image|use|text)\b")
            .expect("valid regex")
    })
}

fn font_face_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)@font-face\s*\{").expect("valid regex"))
}

pub fn is_text_only_exempt(scene: &Value) -> (bool, String) {
    if !scene.is_object() {
        return (false, String::new());
    }
    if py_str_or_empty(scene.get("visual"))
        .trim()
        .eq_ignore_ascii_case("sources")
    {
        return (true, "sources end card".to_string());
    }
    let reason = py_str_or_empty(scene.get("text_only_reason"))
        .trim()
        .to_string();
    if !reason.is_empty() {
        return (true, reason);
    }
    (false, String::new())
}

pub fn count_scene_graphics(html: &str, scene_dir: &str) -> Value {
    let mut asset_files = 0usize;
    let mut seen: HashSet<String> = HashSet::new();
    for raw_ref in extract_local_refs(html) {
        let clean = raw_ref
            .split('#')
            .next()
            .unwrap_or("")
            .split('?')
            .next()
            .unwrap_or("")
            .trim()
            .to_string();
        if clean.is_empty() || !seen.insert(clean.clone()) {
            continue;
        }
        let ext = Path::new(&clean)
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| format!(".{}", e.to_ascii_lowercase()))
            .unwrap_or_default();
        if !GRAPHIC_EXTENSIONS.contains(&ext.as_str()) {
            continue;
        }
        if Path::new(&clean).is_absolute() {
            continue;
        }
        let full = Path::new(scene_dir).join(&clean);
        if full.is_file() {
            asset_files += 1;
        }
    }
    let mut inline_svg = 0usize;
    for cap in svg_block_re().captures_iter(html) {
        if let Some(body) = cap.get(1) {
            if svg_paint_re().is_match(body.as_str()) {
                inline_svg += 1;
            }
        }
    }
    let font_faces = font_face_re().find_iter(html).count();
    json!({
        "asset_files": asset_files,
        "inline_svg": inline_svg,
        "font_faces": font_faces,
        "graphics": asset_files + inline_svg,
    })
}

pub fn required_asset_roles(scene: &Value) -> Vec<String> {
    if !scene.is_object() {
        return Vec::new();
    }
    let mut out = Vec::new();
    if let Some(assets) = scene.get("assets").and_then(Value::as_array) {
        for item in assets {
            if !item.is_object() {
                continue;
            }
            let role = py_str_or_empty(item.get("role"))
                .trim()
                .to_ascii_lowercase();
            if (role == "subject" || role == "diagram") && !out.contains(&role) {
                out.push(role);
            }
        }
    }
    out
}

pub fn asset_floor_findings(scene: &Value, html: &str, scene_dir: &str, mode: &str) -> Vec<String> {
    if mode != "authored" {
        return Vec::new();
    }
    let (exempt, _) = is_text_only_exempt(scene);
    if exempt {
        return Vec::new();
    }
    let counts = count_scene_graphics(html, scene_dir);
    let mut findings = Vec::new();
    if counts["graphics"].as_u64().unwrap_or(0) == 0 {
        findings.push(
            "this scene ships NO real graphic — no image/video asset and no inline SVG that draws anything. A frame of text on a gradient is the zero-LLM fallback, not an authored composition. Either call generate_asset for the imagery this beat needs (illustration, diagram, background texture) or build a real supporting graphic inline (chart, gauge, drawn icon). If this beat genuinely must be text-only (a hold or a transition), that is allowed — but it has to be declared with a text_only_reason on the scene rather than left as an accident."
                .to_string(),
        );
    }
    let roles = required_asset_roles(scene);
    if !roles.is_empty() && counts["asset_files"].as_u64().unwrap_or(0) == 0 {
        let briefs: Vec<String> = scene
            .get("assets")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter(|item| {
                        item.is_object()
                            && matches!(
                                py_str_or_empty(item.get("role"))
                                    .to_ascii_lowercase()
                                    .as_str(),
                                "subject" | "diagram"
                            )
                    })
                    .map(|item| {
                        py_str_or_empty(item.get("prompt"))
                            .chars()
                            .take(90)
                            .collect()
                    })
                    .collect()
            })
            .unwrap_or_default();
        findings.push(format!(
            "this beat was briefed for a real {} image and ships none — inline SVG does NOT substitute for it, because that role exists for imagery a composition cannot draw itself. Call generate_asset with the brief and reference the path it returns. Brief: {}",
            roles.join("/"),
            briefs.join(" | ")
        ));
    }
    let prepared: Vec<String> = scene
        .get("resolved_assets")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter(|item| item.is_object())
                .filter_map(|item| {
                    let p = py_str_or_empty(item.get("path"));
                    if p.is_empty() {
                        None
                    } else {
                        Some(p)
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    if !prepared.is_empty() {
        let refs: HashSet<String> = extract_local_refs(html)
            .into_iter()
            .map(|r| {
                r.split('#')
                    .next()
                    .unwrap_or("")
                    .split('?')
                    .next()
                    .unwrap_or("")
                    .to_string()
            })
            .collect();
        let unused: Vec<String> = prepared.into_iter().filter(|p| !refs.contains(p)).collect();
        if !unused.is_empty() {
            findings.push(format!(
                "prepared storyboard assets are not used by the composition: {}. Reference every prepared subject/diagram path; generating an asset and then hiding it does not satisfy the visual brief.",
                unused.join(", ")
            ));
        }
    }
    findings
}

#[allow(clippy::too_many_arguments)]
pub fn scene_telemetry(
    scene: &Value,
    html: &str,
    scene_dir: &str,
    mode: &str,
    fill: Option<&Value>,
    rounds: i64,
    tokens: i64,
    gate_findings_len: usize,
    craft_reads: &[String],
) -> Value {
    let counts = count_scene_graphics(html, scene_dir);
    let (exempt, exempt_reason) = is_text_only_exempt(scene);
    let fill_obj = fill.and_then(Value::as_object);
    let span = fill_obj
        .and_then(|f| f.get("span").and_then(Value::as_f64))
        .map(|v| json!(py_round(v, 4)))
        .unwrap_or(Value::Null);
    let bottom_dead = fill_obj
        .and_then(|f| f.get("bottom_dead").and_then(Value::as_f64))
        .map(|v| json!(py_round(v, 4)))
        .unwrap_or(Value::Null);
    let top_dead = fill_obj
        .and_then(|f| f.get("top_dead").and_then(Value::as_f64))
        .map(|v| json!(py_round(v, 4)))
        .unwrap_or(Value::Null);
    let paint_nodes = fill_obj
        .and_then(|f| f.get("nodes").cloned())
        .unwrap_or(Value::Null);
    let mut rec = json!({
        "scene_id": scene.get("id").cloned().unwrap_or(Value::Null),
        "mode": mode,
        "span": span,
        "bottom_dead": bottom_dead,
        "top_dead": top_dead,
        "paint_nodes": paint_nodes,
        "asset_files": counts["asset_files"],
        "inline_svg": counts["inline_svg"],
        "graphics": counts["graphics"],
        "font_faces": counts["font_faces"],
        "html_bytes": html.chars().count(),
        "author_rounds": rounds,
        "author_tokens": tokens,
        "gate_findings": gate_findings_len,
        "narrative_role": py_str_or_empty(scene.get("narrative_role")),
        "blueprint": py_str_or_empty(scene.get("blueprint")),
        "shot_recipe": py_str_or_empty(scene.get("shot_recipe")),
        "shot_contract_version": py_str_or_empty(scene.get("shot_contract_version")),
        "motion_family": py_str_or_empty(scene.get("motion_family")),
        "shot_energy": scene.get("shot_energy").and_then(Value::as_i64).unwrap_or(0),
        "qa_progresses": scene.get("qa_progresses").and_then(Value::as_array).cloned().unwrap_or_default(),
        "hold_s": scene.get("hold_s").and_then(Value::as_f64).unwrap_or(0.0),
        "plan_findings": scene.get("plan_findings").and_then(Value::as_array).map(Vec::len).unwrap_or(0),
        "transition_in": py_str_or_empty(scene.get("transition_in")),
        "timeline_contract_version": py_str_or_empty(scene.get("timeline_contract_version")),
        "content_duration_s": scene.get("content_duration_s").and_then(Value::as_f64).unwrap_or(0.0),
        "render_duration_s": scene.get("render_duration_s").and_then(Value::as_f64).unwrap_or(0.0),
        "transition_in_duration_s": scene.get("transition_in_duration_s").and_then(Value::as_f64).unwrap_or(0.0),
        "outgoing_handle_s": scene.get("outgoing_handle_s").and_then(Value::as_f64).unwrap_or(0.0),
        "resolved_assets": scene.get("resolved_assets").and_then(Value::as_array).map(Vec::len).unwrap_or(0),
        "craft_reads": craft_reads,
    });
    if exempt {
        rec["text_only_exempt"] = Value::String(exempt_reason);
    }
    rec
}

pub fn scene_grade(html: &str, scene_dir: &str, mode: &str) -> &'static str {
    if mode != "authored" {
        return "template";
    }
    let counts = count_scene_graphics(html, scene_dir);
    if counts["graphics"].as_u64().unwrap_or(0) > 0 {
        "authored_rich"
    } else {
        "authored_bare"
    }
}

pub fn is_regression(old_grade: &str, new_grade: &str) -> bool {
    let old_idx = GRADE_ORDER.iter().position(|&g| g == old_grade);
    let new_idx = GRADE_ORDER.iter().position(|&g| g == new_grade);
    match (old_idx, new_idx) {
        (Some(o), Some(n)) => n < o,
        _ => old_grade != new_grade,
    }
}

pub fn film_quality_summary(records: &[Value]) -> Value {
    if records.is_empty() {
        return json!({"scenes": 0, "measured": 0});
    }
    let spans: Vec<f64> = records
        .iter()
        .filter_map(|r| r.get("span").and_then(Value::as_f64))
        .collect();
    let deads: Vec<f64> = records
        .iter()
        .filter_map(|r| r.get("bottom_dead").and_then(Value::as_f64))
        .collect();
    let graphics: Vec<i64> = records
        .iter()
        .map(|r| r.get("graphics").and_then(Value::as_i64).unwrap_or(0))
        .collect();
    let total_g: i64 = graphics.iter().sum();
    let mean_span = if spans.is_empty() {
        Value::Null
    } else {
        json!(py_round(
            spans.iter().sum::<f64>() / (spans.len() as f64),
            4
        ))
    };
    let min_span = if spans.is_empty() {
        Value::Null
    } else {
        json!(py_round(
            spans.iter().copied().fold(f64::INFINITY, f64::min),
            4
        ))
    };
    let mean_dead = if deads.is_empty() {
        Value::Null
    } else {
        json!(py_round(
            deads.iter().sum::<f64>() / (deads.len() as f64),
            4
        ))
    };
    let max_dead = if deads.is_empty() {
        Value::Null
    } else {
        json!(py_round(
            deads.iter().copied().fold(f64::NEG_INFINITY, f64::max),
            4
        ))
    };
    let mut craft_entries: Vec<String> = records
        .iter()
        .flat_map(|r| {
            r.get("craft_reads")
                .and_then(Value::as_array)
                .map(|a| a.iter().map(py_str).collect::<Vec<_>>())
                .unwrap_or_default()
        })
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    craft_entries.sort();

    json!({
        "scenes": records.len(),
        "measured": spans.len(),
        "authored": records.iter().filter(|r| r.get("mode").and_then(Value::as_str) == Some("authored")).count(),
        "mean_span": mean_span,
        "min_span": min_span,
        "mean_bottom_dead": mean_dead,
        "max_bottom_dead": max_dead,
        "total_graphics": total_g,
        "scenes_without_graphics": graphics.iter().filter(|&&g| g == 0).count(),
        "mean_graphics": py_round((total_g as f64) / (graphics.len() as f64), 2),
        "scenes_with_font_face": records.iter().filter(|r| r.get("font_faces").and_then(Value::as_i64).unwrap_or(0) > 0).count(),
        "scenes_using_craft": records.iter().filter(|r| r.get("craft_reads").and_then(Value::as_array).is_some_and(|a| !a.is_empty())).count(),
        "craft_entries_read": craft_entries,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "tofu-media-quality-{tag}-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[test]
    fn asset_floor_grading_regression_and_quality_summary_track_scene_richness() {
        let dir = temp_dir("scene");
        let assets = dir.join("assets");
        std::fs::create_dir_all(&assets).expect("assets");
        std::fs::write(assets.join("hero.png"), b"png").expect("hero");

        assert!(is_text_only_exempt(&json!({"visual": "sources"})).0);
        assert!(is_text_only_exempt(&json!({"text_only_reason": "dramatic pause"})).0);
        assert!(!is_text_only_exempt(&json!({"visual": "metric"})).0);

        let bare_html = "<div><h1>Only text</h1></div>";
        let svg_html = "<svg><path d=\"M0 0 L10 10\"/></svg>";
        let img_html = "<img src=\"assets/hero.png\"/>";
        let dir_s = dir.to_str().unwrap();

        assert_eq!(scene_grade(bare_html, dir_s, "template"), "template");
        assert_eq!(scene_grade(bare_html, dir_s, "authored"), "authored_bare");
        assert_eq!(scene_grade(svg_html, dir_s, "authored"), "authored_rich");
        assert_eq!(scene_grade(img_html, dir_s, "authored"), "authored_rich");
        assert!(is_regression("authored_rich", "authored_bare"));
        assert!(!is_regression("authored_bare", "authored_rich"));

        // Scene requiring subject asset flags missing image even when inline SVG is present.
        let briefed = json!({
            "id": "s1",
            "assets": [{"role": "subject", "prompt": "satellite dish"}],
            "resolved_assets": [{"path": "assets/hero.png"}]
        });
        let findings = asset_floor_findings(&briefed, svg_html, dir_s, "authored");
        assert_eq!(findings.len(), 2);
        assert!(
            findings[0].contains("inline SVG does NOT substitute"),
            "{}",
            findings[0]
        );
        assert!(
            findings[1].contains("prepared storyboard assets are not used"),
            "{}",
            findings[1]
        );
        assert!(asset_floor_findings(&briefed, img_html, dir_s, "authored").is_empty());

        let summary = film_quality_summary(&[
            json!({"mode": "authored", "span": 0.72, "bottom_dead": 0.14, "graphics": 2, "font_faces": 1, "craft_reads": ["hook"]}),
            json!({"mode": "template", "span": 0.50, "bottom_dead": 0.30, "graphics": 0, "font_faces": 0, "craft_reads": []}),
        ]);
        assert_eq!(summary["scenes"], json!(2));
        assert_eq!(summary["authored"], json!(1));
        assert_eq!(summary["scenes_without_graphics"], json!(1));
        assert_eq!(summary["craft_entries_read"], json!(["hook"]));

        std::fs::remove_dir_all(&dir).expect("cleanup");
    }
}
