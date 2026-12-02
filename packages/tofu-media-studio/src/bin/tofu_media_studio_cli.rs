//! Pure-Rust CLI & persistent JSON-lines RPC daemon for `tofu-media-studio`
//! (zero CPython / libpython linkage).

#![forbid(unsafe_code)]

use std::env;
use std::io::{self, BufRead, IsTerminal, Read, Write};
use std::process;

use serde_json::{json, Map, Value};
use tofu_media_studio::rpc::{dispatch_op, RpcState};

const USAGE: &str = "\
tofu-media-studio-cli — pure-Rust slides & motion-video engine + RPC daemon (zero libpython)

USAGE:
  tofu-media-studio-cli <OPERATION> [--json <PAYLOAD>]
  tofu-media-studio-cli jsonl

KEY OPERATIONS:
  version / health                     Crate version and health check
  slides_contracts_*                   Slide request contract normalizers
  slides_material_*                    Lossless evidence cards & exact numbers
  slides_coverage_*                    Figure index, headline inventory & coverage gaps
  slides_creative_plan_*               Deck storyboard contract & page packet
  slides_components_expand             Semantic PPTD component expansion
  slides_richtext_parse                PPTD rich text → paragraphs/runs
  slides_pptd_*                        Theme resolution, WCAG contrast & deck validation
  slides_motion_*                      Slide motion validation & OOXML timing builder
  slides_render_html_*                 PPTD → HTML/CSS/SVG page & chart renderer
  slides_layout_*                      Layout QA geometry, collisions, relayout & repairs
  slides_patch_apply_ops               Deterministic page patch operations
  slides_author_*                      Page validation, grounding, legibility & prompt builders
  slides_recipe_*                      Outline parsing/scoring/gates & review evidence
  slides_pptx_qa_inspect               Bounded PPTX ZIP/OOXML package validator
  motion_srt_*                         SRT timestamp & cue parser
  motion_storyboard_build              Zero-LLM greedy SRT storyboard builder
  motion_timeline_*                    NLE program timeline & visual handle contract
  motion_shot_*                        Shot recipe catalog, selection & validation
  motion_creative_plan_*               Film/scene plan normalizer & frame packet
  motion_template_*                    Kinetic-type fallback HTML & capacity math
  motion_gates_*                       Storyboard, budget, HTML contract & fidelity gates
  motion_quality_*                     Scene graphics, asset floor, grade & telemetry
  motion_subtitle_*                    Geometry-bound ASS builder & CJK/Latin wrapper
  motion_fonts_*                       @font-face CSS, undeclared/CJK fallback checks
  motion_assets_*                      Extension whitelist & local ref containment
  motion_audio_cues_*                  Beat grid verification, cue timing & FFmpeg mix graph
  motion_concat_*                      Spec uniformity, xfade filter graph & burn filters
  motion_continuity_*                  Continuity plan & boundary sample validation
  motion_render_*                      Gate JSON verdict & failure classification
  motion_recipe_*                      Fact cards, script normalization & scoring
  motion_scene_author_*                Scene prompt assembly & transient fault classification
  jsonl                                Persistent JSON-lines RPC daemon
";

fn run_single(op: &str, inline_json: Option<&str>) -> Result<(), String> {
    let raw = match inline_json {
        Some(s) => s.to_owned(),
        None => {
            if io::stdin().is_terminal() {
                "{}".to_owned()
            } else {
                let mut buf = String::new();
                io::stdin()
                    .read_to_string(&mut buf)
                    .map_err(|e| format!("failed to read stdin: {e}"))?;
                buf
            }
        }
    };
    let trimmed = raw.trim();
    let payload: Value = if trimmed.is_empty() {
        Value::Object(Map::new())
    } else {
        serde_json::from_str(trimmed).map_err(|e| format!("invalid json payload: {e}"))?
    };
    let mut state = RpcState::new();
    let result = dispatch_op(&mut state, op, &payload).map_err(|e| e.to_json_string())?;
    let mut stdout = io::stdout().lock();
    let encoded =
        serde_json::to_string(&result).map_err(|e| format!("failed to serialize output: {e}"))?;
    writeln!(stdout, "{encoded}").map_err(|e| format!("failed to write stdout: {e}"))?;
    Ok(())
}

fn run_jsonl() -> Result<(), String> {
    let stdin = io::stdin();
    let mut stdout = io::stdout().lock();
    let mut state = RpcState::new();
    for line_res in stdin.lock().lines() {
        let line = line_res.map_err(|e| format!("stdin read error: {e}"))?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let response: Value = match serde_json::from_str::<Value>(trimmed) {
            Err(err) => json!({
                "ok": false,
                "error": format!("invalid json: {err}"),
            }),
            Ok(req) => {
                let id = req.get("id").cloned();
                let op = req.get("op").and_then(Value::as_str).unwrap_or("");
                let default_payload = Value::Object(Map::new());
                let payload = req.get("payload").unwrap_or(&default_payload);
                match dispatch_op(&mut state, op, payload) {
                    Ok(res) => {
                        let mut obj = Map::new();
                        obj.insert("ok".into(), Value::Bool(true));
                        obj.insert("result".into(), res);
                        if let Some(id_val) = id {
                            obj.insert("id".into(), id_val);
                        }
                        Value::Object(obj)
                    }
                    Err(err) => {
                        let mut obj = err.to_response_map();
                        if let Some(id_val) = id {
                            obj.insert("id".into(), id_val);
                        }
                        Value::Object(obj)
                    }
                }
            }
        };
        let encoded = serde_json::to_string(&response)
            .map_err(|e| format!("response serialize error: {e}"))?;
        writeln!(stdout, "{encoded}").map_err(|e| format!("stdout write error: {e}"))?;
        stdout
            .flush()
            .map_err(|e| format!("stdout flush error: {e}"))?;
    }
    Ok(())
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help" | "help") {
        print!("{USAGE}");
        return;
    }
    if matches!(args[0].as_str(), "-V" | "--version") {
        println!("tofu-media-studio-cli {}", tofu_media_studio::VERSION);
        return;
    }
    let op = args[0].as_str();
    let res = if op == "jsonl" {
        run_jsonl()
    } else {
        let mut inline_json: Option<&str> = None;
        let mut i = 1;
        while i < args.len() {
            if args[i] == "--json" && i + 1 < args.len() {
                inline_json = Some(args[i + 1].as_str());
                i += 2;
            } else {
                inline_json = Some(args[i].as_str());
                i += 1;
            }
        }
        run_single(op, inline_json)
    };
    if let Err(err) = res {
        eprintln!("{err}");
        process::exit(1);
    }
}
