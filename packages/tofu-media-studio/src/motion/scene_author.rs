//! Per-scene author pure-domain helpers (port of `packages/tofu-media-studio/src`).

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{json, Value};

use crate::common::{py_float_str, py_str_or_empty};
use crate::motion::creative_plan::{frame_packet, normalise_scene_plan};
use crate::motion::fonts::{font_face_css, CJK_SANS_FAMILY};

pub const DEFAULT_TOKEN_BUDGET: i64 = 90_000;
pub const MAX_TOKENS_PER_ROUND: i64 = 8_192;
pub const TRANSIENT_ATTEMPTS: i64 = 3;
pub const TRANSIENT_BACKOFF_S: f64 = 2.0;

pub const TRANSIENT_MARKERS: &[&str] = &[
    "read timed out",
    "readtimeout",
    "timed out",
    "timeout",
    "connection reset",
    "connection aborted",
    "connection error",
    "connectionreset",
    "remote end closed",
    "broken pipe",
    "temporarily unavailable",
    "service unavailable",
    "bad gateway",
    "too many requests",
    "rate limit",
    "ratelimit",
    " 429",
    "http 429",
    " 502",
    " 503",
    " 504",
    "not logged in",
    "no valid oauth token",
    "token expired",
    "invalid_grant",
    "unauthorized",
    "http 401",
    "all providers failed",
    "no slot available",
    "no healthy",
];

static DURATION_ATTR_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"data-duration="([0-9.]+)""#).expect("valid regex"));

pub fn is_transient_fault(exc_type_name: &str, mro_names: &[String], exc_str: &str) -> bool {
    for cls in mro_names {
        if cls == "KeyboardInterrupt" || cls == "SystemExit" {
            return false;
        }
    }
    if exc_type_name == "KeyboardInterrupt" || exc_type_name == "SystemExit" {
        return false;
    }
    let blob = format!("{exc_type_name}: {exc_str}").to_lowercase();
    TRANSIENT_MARKERS.iter().any(|m| blob.contains(m))
}

pub fn scene_author_tools() -> Value {
    json!([
        {
            "type": "function",
            "function": {
                "name": "write_composition",
                "description": "Write this scene's composition HTML. Overwrites any previous attempt. Call composition_check afterwards to verify it passes the static gate.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "html": {
                            "type": "string",
                            "description": "The COMPLETE index.html document."
                        }
                    },
                    "required": ["html"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "composition_check",
                "description": "Run the full static gate on the composition written so far: the contract/determinism checks PLUS the real renderer gates (lint = fonts + contract, validate = headless-Chrome runtime errors + WCAG contrast, inspect = text overflowing its container across the timeline). Returns the error list — empty means it passes.",
                "parameters": {
                    "type": "object",
                    "properties": {}
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "web_search",
                "description": "Search the web for reference material — official brand SVG logos, product screenshots, factual detail for the on-screen text.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "query": {"type": "string"}
                    },
                    "required": ["query"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "generate_asset",
                "description": "Create a real image asset for this scene from a text prompt (background texture, diagram, icon, illustration) and store it on disk. Returns the scene-relative path to reference in your HTML, e.g. \"assets/ab12cd.png\" — use it as <img src=\"...\"> or in CSS background-image. Assets are content-addressed and shared across scenes, so an identical prompt costs nothing the second time. Prefer this over a text-only card: a frame with a real graphic is the whole point. Say what STYLE you want (flat vector / UI illustration / paper-cut collage / photographic) or you will get a photorealistic default.\nA BACKGROUND MUST RECEDE. When the asset sits behind text or a chart, push it back so it never competes with the content: low opacity AND a darkening filter (e.g. \"opacity:.35; filter:brightness(.45) saturate(.8)\"), or a gradient scrim over it. Measured failure to avoid: an asset used at opacity .25 with NO filter kept its hard-edged blocks fully legible, and they cut straight through the bar chart in front of them. Opacity alone does not make a busy image recede. If the asset is the SUBJECT (a hero illustration, an icon) rather than a background, that rule does not apply — give it real size and let it read.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "prompt": {
                            "type": "string",
                            "description": "Subject + style + palette + negative constraints."
                        },
                        "width": {
                            "type": "integer",
                            "description": "512-2048, multiple of 8."
                        },
                        "height": {
                            "type": "integer",
                            "description": "512-2048, multiple of 8."
                        }
                    },
                    "required": ["prompt"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "fetch_url",
                "description": "Fetch one URL (e.g. an official SVG asset page).",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "url": {"type": "string"}
                    },
                    "required": ["url"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "craft_reference",
                "description": "Read the FULL text of one motion rule, scene blueprint or frame preset from the craft corpus — working GSAP code and exact parameters, far beyond the summary in the craft guide. Pass a name exactly as the craft index printed it (e.g. \"3d-text-depth-layers\", \"biennale-yellow\"). Read one before authoring a beat that needs real choreography.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "name": {
                            "type": "string",
                            "description": "Entry name from the craft index."
                        }
                    },
                    "required": ["name"]
                }
            }
        }
    ])
}

/// Nearest supported aspect-ratio token for a requested pixel size.
pub fn aspect_ratio_for(width: i64, height: i64) -> &'static str {
    if height <= 0 {
        return "1:1";
    }
    let ratio = (width as f64) / (height as f64);
    let candidates = [
        ("1:1", 1.0_f64),
        ("16:9", 16.0 / 9.0),
        ("9:16", 9.0 / 16.0),
        ("4:3", 4.0 / 3.0),
        ("3:4", 3.0 / 4.0),
    ];
    let mut best = "1:1";
    let mut best_d = 1e9_f64;
    for (token, value) in candidates {
        let d = (ratio - value).abs();
        if d < best_d {
            best = token;
            best_d = d;
        }
    }
    best
}

pub fn check_draft_duration(html: &str, duration: f64) -> bool {
    let Some(caps) = DURATION_ATTR_RE.captures(html) else {
        return false;
    };
    let Ok(parsed) = caps[1].parse::<f64>() else {
        return false;
    };
    (parsed - duration).abs() <= 0.01
}

pub fn shared_scene_prompt_prefix(
    width: i64,
    height: i64,
    total_scenes: i64,
    contract: &str,
    craft: &str,
    skeleton: &str,
) -> String {
    format!(
        "You are authoring ONE scene of a {total_scenes}-scene motion-graphics \
video. Write a single self-contained HTML composition for it.\n\
The shared film frame is {width}x{height} px.\n\n\
## Hard requirements\n\
1. Call write_composition with the COMPLETE document, then \
composition_check. Iterate until the check returns no errors.\n\
2. The composition must satisfy the contract below exactly \
(data-composition-id / data-start / data-duration / data-width / \
data-height, ONE paused GSAP timeline registered on \
window.__timelines under the SAME key as data-composition-id).\n\
   The animation runtime is already staged at \
\"assets/gsap-3.14.2.min.js\". Load that exact local file with a \
<script src=\"assets/gsap-3.14.2.min.js\"></script> tag. Never use a \
CDN or network fallback: the render browser has no external network.\n\
3. DETERMINISM: no Date.now(), Math.random(), performance.now(), \
requestAnimationFrame, setInterval, or infinite repeats.\n\
4. Visual quality is the point. Pick ONE archetype from the craft \
guide below that fits this beat, then build it with a real type \
hierarchy (eyebrow / headline / caption at clearly different sizes), \
STAGGERED entrances, and at least one supporting graphic (rule, bar, \
number, icon or divider). A single centred line on a gradient is the \
fallback we are replacing and is not acceptable output.\n\
5. REAL IMAGERY IS AVAILABLE — use it when the beat calls for it. \
Call generate_asset to create a background texture, an illustration \
or a diagram; it returns a scene-relative path like \
\"assets/ab12cd.png\" that you reference with <img src=\"...\"> or CSS \
background-image. You may also paste a fetched brand SVG inline. \
What you may NOT do is reference a local file you did not create: \
every src/url() must resolve inside this scene directory, no \"../\", \
no absolute paths — the gate rejects those before rendering.\n\
6. Text must be HTML-escaped and fit inside the frame at the chosen \
font size.\n\n\
## Composition contract\n{contract}\n\n\
## Motion craft — how to make this LOOK designed\n{craft}\n\n\
## Reference skeleton (a STARTING POINT, not the target quality)\n\
```html\n{skeleton}\n```\n\n"
    )
}

#[allow(clippy::too_many_arguments)]
pub fn build_scene_prompt(
    scene: &Value,
    shared_prefix: &str,
    duration: f64,
    scene_index: usize,
    total_scenes: usize,
    font_rel: &str,
    theme_block_css: Option<(&str, &str, &str)>,
    craft_index_text: &str,
    reference_body: Option<&str>,
) -> (Value, String) {
    let norm_scene = normalise_scene_plan(scene, scene_index, total_scenes, "", "");
    let packet = frame_packet(&norm_scene, reference_body);
    let text = py_str_or_empty(norm_scene.get("text")).trim().to_string();
    let visual = py_str_or_empty(norm_scene.get("visual")).trim().to_string();

    let mut brief_block = String::new();
    let briefed: Vec<&Value> = norm_scene
        .get("assets")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter(|a| a.is_object()).collect())
        .unwrap_or_default();
    if !briefed.is_empty() {
        let mut lines: Vec<String> = Vec::new();
        for a in briefed {
            let role_raw = py_str_or_empty(a.get("role")).trim().to_lowercase();
            let role = if role_raw.is_empty() {
                "background".to_string()
            } else {
                role_raw
            };
            let prompt_txt = py_str_or_empty(a.get("prompt")).trim().to_string();
            let must = if role == "subject" || role == "diagram" {
                "REQUIRED — a real generated file, inline SVG does NOT substitute"
            } else {
                "optional texture"
            };
            lines.push(format!(
                "  - role={role} ({must})\n    prompt: {prompt_txt}"
            ));
        }
        brief_block = format!(
            "\n## Asset brief for THIS beat (from the storyboard)\n\
Call generate_asset for each REQUIRED item below, then reference \
the scene-relative path it returns. Refine the prompt if you can \
make it better — but do not silently skip a required item and \
draw an SVG instead: that role exists for imagery a composition \
cannot draw itself.\n{}\n",
            lines.join("\n")
        );
    }

    let prepared: Vec<&Value> = norm_scene
        .get("resolved_assets")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter(|a| {
                    a.is_object()
                        && a.get("path")
                            .is_some_and(|p| !py_str_or_empty(Some(p)).is_empty())
                })
                .collect()
        })
        .unwrap_or_default();
    if !prepared.is_empty() {
        let lines: Vec<String> = prepared
            .iter()
            .map(|a| {
                let role = a
                    .get("role")
                    .map(|v| match v {
                        Value::Null => "None".to_string(),
                        _ => py_str_or_empty(Some(v)),
                    })
                    .unwrap_or_else(|| "None".to_string());
                let path = py_str_or_empty(a.get("path"));
                let prompt = py_str_or_empty(a.get("prompt"));
                let target = py_str_or_empty(a.get("semantic_target"));
                format!("  - role={role}: {path}\n    brief: {prompt}\n    must show: {target} ")
            })
            .collect();
        brief_block.push_str(&format!(
            "\n## Prepared generated/stock assets (verified on disk — use \
these exact paths)\n{}\n\
Do not regenerate these assets. Reference every required \
path in the composition; stock-video paths belong in a local \
<video muted playsinline> element, image/GIF paths in <img> \
or CSS. An unused prepared asset is a failed storyboard \
obligation.\n",
            lines.join("\n")
        ));
    }

    let font_block = if let Some((theme_css, css, body_fam)) = theme_block_css {
        format!(
            "\n## Film theme + typefaces (already staged in this scene)\n\
{theme_css}\n\n\
Put these @font-face rules in your <style> verbatim, then set \
the families on your text (body default: \
`font-family: '{body_fam}', \
Inter, sans-serif` — CJK glyphs resolve from the staged face):\n\
```css\n{css}\n```\n\
Never name a family you have not declared this way (PingFang SC, \
Microsoft YaHei, Source Han Sans…): naming an absent face does \
not get you that face, it silently falls back.\n"
        )
    } else if !font_rel.is_empty() {
        let ff_css = font_face_css(font_rel, CJK_SANS_FAMILY);
        format!(
            "\n## Typeface (already staged in this scene)\n\
This scene ships a CJK **sans** face. The host's only installed \
Chinese font is a SERIF, so WITHOUT this the frame silently \
renders in a serif nobody chose. Put this rule in your <style> \
and set it on your text:\n\
```css\n{ff_css}\n\
body {{ font-family: '{CJK_SANS_FAMILY}', Inter, sans-serif; }}\n\
```\n\
Never name a family you have not declared this way (PingFang SC, \
Microsoft YaHei, Source Han Sans…): naming an absent face does \
not get you that face, it silently falls back.\n"
        )
    } else {
        String::new()
    };

    let craft_block = if !craft_index_text.is_empty() {
        format!(
            "## Craft corpus (deep reference — READ ONE BEFORE YOU AUTHOR)\n\
These are complete, working techniques with real GSAP code — \
the craft guide above is only a summary of the same \
discipline. Choose the ONE entry whose tags best match this \
beat and call craft_reference with its name to read it in \
full, THEN author. Composing a proven technique beats \
inventing one.\n\
{craft_index_text}\n\n"
        )
    } else {
        String::new()
    };

    let scene_id = match norm_scene.get("id") {
        None | Some(Value::Null) => "None".to_string(),
        Some(v) => py_str_or_empty(Some(v)),
    };
    let dur_str = py_float_str(duration);
    let narration = if text.is_empty() { "(none)" } else { &text };
    let visual_line = if visual.is_empty() {
        String::new()
    } else {
        format!("- visual direction: {visual}\n")
    };

    let prompt = format!(
        "{shared_prefix}## This scene\n\
- id: {scene_id}\n\
- index: {scene_index} of {total_scenes}\n\
- EXACT duration: {dur_str} seconds (data-duration MUST be this)\n\
- narration (spoken over this scene): {narration}\n\
{visual_line}{brief_block}{packet}{font_block}{craft_block}"
    );
    (norm_scene, prompt)
}

pub fn append_seed_and_qa_prompt(
    base_prompt: &str,
    seed_html: &str,
    pending: &[String],
    extra_findings: &[String],
    edit_instruction: &str,
) -> String {
    let mut prompt = base_prompt.to_string();
    let qa_notes: Vec<&str> = extra_findings
        .iter()
        .map(|s| s.as_str())
        .filter(|s| !s.trim().is_empty())
        .collect();
    if !seed_html.is_empty() {
        if !qa_notes.is_empty() {
            let bullets = qa_notes
                .iter()
                .take(8)
                .map(|e| format!("- {e}"))
                .collect::<Vec<_>>()
                .join("\n");
            prompt.push_str(&format!(
                "\n## Visual design review (a senior designer looked at the \
RENDERED frame and filed these — they are the point of this \
round)\n{bullets}\n"
            ));
        }
        let instruction = edit_instruction.trim();
        if !instruction.is_empty() {
            let clipped: String = instruction.chars().take(600).collect();
            prompt.push_str(&format!(
                "\n## User revision request (the user watched this exact \
scene and asked for ONE change — it is the point of this \
round)\n\
«{clipped}»\n\
Apply EXACTLY that change and nothing else: keep the \
composition's layout language, palette, typefaces, timeline \
and duration contract intact unless the request explicitly \
asks to change them. If the request names text to replace, \
quote the rest of the copy verbatim.\n"
            ));
        }
        let findings_part = if !pending.is_empty() {
            let bullets = pending
                .iter()
                .take(8)
                .map(|e| format!("- {e}"))
                .collect::<Vec<_>>()
                .join("\n");
            format!("Outstanding gate findings:\n{bullets}\n")
        } else {
            "It passes the programmatic gates as written \
— the design review above is what to fix.\n"
                .to_string()
        };
        let seed_clipped: String = seed_html.chars().take(20000).collect();
        prompt.push_str(&format!(
            "\n## Work in progress (resume this, do not start over)\n\
A previous attempt produced the composition below. Improve it \
from there: call write_composition with an IMPROVED full \
document, then composition_check.\n\
{findings_part}```html\n{seed_clipped}\n```\n"
        ));
    } else if !qa_notes.is_empty() {
        let bullets = qa_notes
            .iter()
            .take(8)
            .map(|e| format!("- {e}"))
            .collect::<Vec<_>>()
            .join("\n");
        prompt.push_str(&format!(
            "\n## Visual design review findings (fix these in your \
composition)\n{bullets}\n"
        ));
    }
    prompt
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aspect_ratio_draft_duration_and_transient_fault_classification_behave_deterministically() {
        assert_eq!(aspect_ratio_for(1920, 1080), "16:9");
        assert_eq!(aspect_ratio_for(1080, 1920), "9:16");
        assert_eq!(aspect_ratio_for(1080, 1440), "3:4");
        assert_eq!(aspect_ratio_for(1080, 0), "1:1");

        assert!(check_draft_duration(
            r#"<div data-duration="4.50"></div>"#,
            4.5
        ));
        assert!(!check_draft_duration(
            r#"<div data-duration="4.80"></div>"#,
            4.5
        ));
        assert!(!check_draft_duration("<div>no duration</div>", 4.5));

        assert!(is_transient_fault("TimeoutError", &[], "request timed out"));
        assert!(is_transient_fault(
            "RuntimeError",
            &[],
            "HTTP 503 Service Unavailable"
        ));
        assert!(!is_transient_fault(
            "ValueError",
            &[],
            "invalid JSON schema"
        ));

        let tools = scene_author_tools();
        let names: Vec<&str> = tools
            .as_array()
            .expect("tools array")
            .iter()
            .filter_map(|t| t["function"]["name"].as_str())
            .collect();
        assert!(names.contains(&"write_composition"), "{names:?}");
        assert!(names.contains(&"composition_check"), "{names:?}");
    }
}
