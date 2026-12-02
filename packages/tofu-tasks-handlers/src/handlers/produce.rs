//! Pure-Rust argument validation, result shaping, badge selection, and
//! work-unit reference derivation for `lib/tasks_pkg/handlers/motion_video.py`.

use serde_json::{json, Map, Value};

use crate::error::RpcError;

fn s(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(Value::Bool(b)) => {
            if *b {
                "True".to_string()
            } else {
                "False".to_string()
            }
        }
        Some(other) => other.to_string(),
    }
}

fn as_i64(v: Option<&Value>) -> Option<i64> {
    match v {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Some(Value::Bool(b)) => Some(i64::from(*b)),
        Some(Value::String(st)) => st.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0) != 0.0,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

pub fn work_unit_kind(fn_name: &str) -> Option<&'static str> {
    match fn_name {
        "produce_video" | "edit_video" | "revert_video" => Some("motion-video"),
        "produce_report" => Some("longform-report"),
        "produce_slides" => Some("slides-deck"),
        "produce_research" => Some("research"),
        _ => None,
    }
}

pub fn work_unit_ref(result: &Value, fn_name: &str) -> Value {
    let Some(obj) = result.as_object() else {
        return Value::Null;
    };
    if obj.get("ok") != Some(&Value::Bool(true)) {
        return Value::Null;
    }
    let task_id = truncate_chars(&s(obj.get("task_id")), 80);
    let Some(kind) = work_unit_kind(fn_name) else {
        return Value::Null;
    };
    if task_id.is_empty() {
        return Value::Null;
    }
    json!({"workUnitRef": {"taskId": task_id, "kind": kind}})
}

pub fn motion_video_badge(fn_name: &str, result: &Value) -> String {
    let ok = result.get("ok").and_then(Value::as_bool).unwrap_or(false);
    let category = s(result.get("category"));
    let cat_or_failed = || {
        if category.is_empty() {
            "failed".to_string()
        } else {
            category.clone()
        }
    };
    match fn_name {
        "motion_video_env_check" => {
            if ok {
                "ready".to_string()
            } else {
                "env-missing".to_string()
            }
        }
        "motion_video_storyboard_check" => {
            if ok {
                "ok".to_string()
            } else {
                let n = result
                    .get("errors")
                    .and_then(Value::as_array)
                    .map(Vec::len)
                    .unwrap_or(0);
                if n > 0 && result.get("span_s").is_some() {
                    format!("{n} errors")
                } else {
                    "failed".to_string()
                }
            }
        }
        "motion_video_check" => {
            if ok {
                "ok".to_string()
            } else {
                cat_or_failed()
            }
        }
        "motion_video_render" => {
            if ok {
                "rendered".to_string()
            } else {
                cat_or_failed()
            }
        }
        "motion_video_probe" => {
            if ok {
                "ok".to_string()
            } else {
                "failed".to_string()
            }
        }
        "motion_video_concat" => {
            if ok {
                "concatenated".to_string()
            } else {
                cat_or_failed()
            }
        }
        "motion_video_narrate" => {
            let degraded = truthy(result.get("degraded"));
            if ok {
                if degraded {
                    "degraded".to_string()
                } else {
                    let n = result
                        .get("scenes")
                        .and_then(Value::as_array)
                        .map(Vec::len)
                        .unwrap_or(0);
                    format!("{n} scenes")
                }
            } else if degraded {
                "degraded".to_string()
            } else if category == "aborted" {
                "aborted".to_string()
            } else {
                "failed".to_string()
            }
        }
        "motion_video_mux" => {
            if ok {
                "muxed".to_string()
            } else {
                cat_or_failed()
            }
        }
        _ => "failed".to_string(),
    }
}

pub fn parse_produce_video_args(fn_args: &Value) -> Value {
    let topic = s(fn_args.get("topic")).trim().to_string();
    if topic.is_empty() {
        return json!({
            "valid": false,
            "result": {"ok": false, "detail": "topic is required"},
            "badge": "failed",
        });
    }
    let aspect_raw = s(fn_args.get("aspect")).trim().to_string();
    let aspect = if aspect_raw.is_empty() {
        "1080x1440".to_string()
    } else {
        aspect_raw
    };
    let (width, height) = match aspect.as_str() {
        "1080x1440" => (1080, 1440),
        "1080x1920" => (1080, 1920),
        "1920x1080" => (1920, 1080),
        "1080x1080" => (1080, 1080),
        _ => (1080, 1440),
    };
    let lang = if s(fn_args.get("lang")).trim() == "en" {
        "en"
    } else {
        "zh"
    };
    let max_scenes = match as_i64(fn_args.get("max_scenes")) {
        Some(v) if v != 0 => v,
        _ => 8,
    }
    .clamp(3, 12);
    let narration = match fn_args.get("narration") {
        None => true,
        Some(v) => truthy(Some(v)),
    };
    let model = s(fn_args.get("model")).trim().to_string();
    let visual_raw = s(fn_args.get("visual_quality")).trim().to_string();
    let visual = if visual_raw.is_empty() {
        "authored".to_string()
    } else {
        visual_raw
    };
    let review_storyboard = fn_args.get("review_storyboard") == Some(&Value::Bool(true));
    json!({
        "valid": true,
        "topic": topic,
        "aspect": aspect,
        "width": width,
        "height": height,
        "lang": lang,
        "max_scenes": max_scenes,
        "narration": narration,
        "model": model,
        "visual_quality": visual,
        "scene_author": visual != "template",
        "review_storyboard": review_storyboard,
    })
}

pub fn build_produce_video_result(job_id: &str, parsed: &Value, creative_mode: &Value) -> Value {
    let lang = s(parsed.get("lang"));
    let visual = s(parsed.get("visual_quality"));
    let review_storyboard = parsed
        .get("review_storyboard")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let quality_hint = if lang == "zh" {
        if visual != "template" {
            "本次为精品画质(每镜定制构图,约 2× 耗时)。"
        } else {
            "本次为标准画质(模板构图,单行文字卡),仅在你要求提速时使用。"
        }
    } else if visual != "template" {
        "This run uses boutique quality (per-scene bespoke composition, ~2× time)."
    } else {
        "This run uses the fast template card (a single centred line) — speed over looks, as requested."
    };
    let mut note = String::from(
        "Accepted, not yet delivered. Video generation continues in the background. \
         Continue other requested work; do not poll just to keep this Chat turn alive. \
         The task panel owns progress and final quality.",
    );
    if review_storyboard {
        note.push_str(
            " The job pauses once for the user to approve or change the storyboard in the task card.",
        );
    }
    json!({
        "result": {
            "ok": true,
            "task_id": job_id,
            "topic": parsed.get("topic").cloned().unwrap_or(Value::String(String::new())),
            "lang": lang,
            "aspect": parsed.get("aspect").cloned().unwrap_or(Value::String(String::new())),
            "creative_mode": creative_mode,
            "visual_quality": visual,
            "quality_hint": quality_hint,
            "review_storyboard": review_storyboard,
            "poll": format!("/api/v4/motion/videos/poll/{job_id}"),
            "note": note,
        },
        "badge": "queued",
    })
}

pub fn parse_produce_report_args(fn_args: &Value) -> Value {
    let topic = s(fn_args.get("topic")).trim().to_string();
    if topic.is_empty() {
        return json!({
            "valid": false,
            "result": {"ok": false, "detail": "topic is required"},
            "badge": "failed",
        });
    }
    let lang = if s(fn_args.get("lang")).trim() == "en" {
        "en"
    } else {
        "zh"
    };
    let depth_raw = s(fn_args.get("depth")).trim().to_string();
    let depth = match depth_raw.as_str() {
        "brief" | "standard" | "deep" => depth_raw,
        _ => "standard".to_string(),
    };
    json!({"valid": true, "topic": topic, "lang": lang, "depth": depth})
}

pub fn build_produce_report_result(
    tid: &str,
    topic: &str,
    lang: &str,
    depth: &str,
    deduped: bool,
) -> Value {
    json!({
        "result": {
            "ok": true,
            "task_id": tid,
            "topic": topic,
            "lang": lang,
            "depth": depth,
            "deduped": deduped,
            "poll": format!("/api/v4/tasks/{tid}"),
            "note": "Report is generating in the background; it will be published as a markdown artifact.",
        },
        "badge": if deduped { "running" } else { "queued" },
    })
}

pub fn parse_produce_slides_args(fn_args: &Value) -> Value {
    let topic = s(fn_args.get("topic")).trim().to_string();
    if topic.is_empty() {
        return json!({
            "valid": false,
            "result": {"ok": false, "detail": "topic is required"},
            "badge": "failed",
        });
    }
    let lang = if s(fn_args.get("lang")).trim() == "en" {
        "en"
    } else {
        "zh"
    };
    let style = s(fn_args.get("style")).trim().to_string();
    let model = s(fn_args.get("model")).trim().to_string();
    let max_pages = match as_i64(fn_args.get("max_pages")) {
        Some(v) if v != 0 => v,
        _ => 12,
    }
    .clamp(3, 20);
    let size_raw = s(fn_args.get("size"));
    let (w, h) = match size_raw.as_str() {
        "1280x720" => (1280, 720),
        "960x540" => (960, 540),
        "720x540" => (720, 540),
        _ => (1280, 720),
    };
    let template_id = s(fn_args.get("template_id")).trim().to_string();
    let review_outline = fn_args.get("review_outline") == Some(&Value::Bool(true));
    let material = s(fn_args.get("material"));
    json!({
        "valid": true,
        "topic": topic,
        "lang": lang,
        "style": style,
        "model": model,
        "max_pages": max_pages,
        "size": [w, h],
        "template_id": template_id,
        "review_outline": review_outline,
        "material": material,
    })
}

pub fn build_produce_slides_result(
    tid: &str,
    parsed: &Value,
    creative_mode: &Value,
    deduped: bool,
) -> Value {
    let template_id = s(parsed.get("template_id"));
    let review_outline = parsed
        .get("review_outline")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mid = if review_outline {
        "It pauses once for the user to approve or change the outline in the card, then "
    } else {
        "It follows its own outline with no approval step; "
    };
    let note = format!(
        "Accepted, not yet delivered. Continue other requested work without polling to keep Chat alive. \
         The deck generates in the background. {mid}every page streams in as a thumbnail; \
         download the PPTX when done."
    );
    json!({
        "result": {
            "ok": true,
            "task_id": tid,
            "topic": parsed.get("topic").cloned().unwrap_or(Value::String(String::new())),
            "lang": parsed.get("lang").cloned().unwrap_or(Value::String(String::new())),
            "style": parsed.get("style").cloned().unwrap_or(Value::String(String::new())),
            "max_pages": parsed.get("max_pages").cloned().unwrap_or(json!(12)),
            "model": parsed.get("model").cloned().unwrap_or(Value::String(String::new())),
            "creative_mode": creative_mode,
            "template_id": if template_id.is_empty() { Value::Null } else { Value::String(template_id) },
            "review_outline": review_outline,
            "deduped": deduped,
            "poll": format!("/api/v4/tasks/{tid}"),
            "download": format!("/api/v4/slides/{tid}/file"),
            "note": note,
        },
        "badge": if deduped { "running" } else { "queued" },
    })
}

pub fn parse_edit_slides_args(fn_args: &Value) -> Value {
    let task_id = s(fn_args.get("task_id")).trim().to_string();
    let instruction = s(fn_args.get("instruction")).trim().to_string();
    let mut pages: Vec<i64> = Vec::new();
    if let Some(arr) = fn_args.get("pages").and_then(Value::as_array) {
        if !arr.is_empty() {
            for item in arr.iter().take(8) {
                if let Some(n) = as_i64(Some(item)) {
                    if n >= 1 && !pages.contains(&n) {
                        pages.push(n);
                    }
                }
            }
        }
    }
    if pages.is_empty() {
        if let Some(n) = as_i64(fn_args.get("page")) {
            if n >= 1 {
                pages.push(n);
            }
        }
    }
    if task_id.is_empty() || instruction.is_empty() || pages.is_empty() {
        return json!({
            "valid": false,
            "result": {
                "ok": false,
                "detail": "task_id, page/pages (1-based) and instruction are required",
            },
            "badge": "failed",
        });
    }
    let lang = if s(fn_args.get("lang")) == "en" {
        "en"
    } else {
        "zh"
    };
    let summary_pages = format!(
        "[{}]",
        pages
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    );
    let summary = format!(
        "pages {summary_pages}: {}",
        truncate_chars(&instruction, 200)
    );
    json!({
        "valid": true,
        "task_id": task_id,
        "instruction": instruction,
        "pages": pages,
        "lang": lang,
        "summary": summary,
    })
}

pub fn build_batch_edit_slides_result(
    task_id: &str,
    pages: &[i64],
    outcomes: &Map<String, Value>,
) -> Value {
    let mut edited: Vec<i64> = Vec::new();
    let mut failed = Map::new();
    let mut pages_map = Map::new();
    for &p in pages {
        let key = p.to_string();
        let entry = outcomes.get(&key);
        let ok_val = entry
            .and_then(|e| e.get("ok"))
            .cloned()
            .unwrap_or(Value::Null);
        let is_ok = truthy(Some(&ok_val));
        let detail = entry
            .and_then(|e| e.get("detail"))
            .cloned()
            .unwrap_or_else(|| Value::String(String::new()));
        if is_ok {
            edited.push(p);
        } else {
            let err_detail = if truthy(Some(&detail)) {
                detail.clone()
            } else {
                Value::String("edit failed".to_string())
            };
            failed.insert(key.clone(), err_detail);
        }
        pages_map.insert(key, json!({"ok": ok_val, "detail": detail}));
    }
    let mut result = Map::new();
    result.insert("ok".to_string(), Value::Bool(!edited.is_empty()));
    result.insert("task_id".to_string(), Value::String(task_id.to_string()));
    result.insert("edited".to_string(), json!(edited));
    result.insert("failed".to_string(), Value::Object(failed));
    result.insert("pages".to_string(), Value::Object(pages_map));
    result.insert(
        "download".to_string(),
        Value::String(format!("/api/v4/slides/{task_id}/file")),
    );
    if !edited.is_empty() {
        result.insert(
            "preview_url".to_string(),
            Value::String(format!("/api/v4/slides/{task_id}/pages/{}.png", edited[0])),
        );
        result.insert(
            "note".to_string(),
            Value::String(format!(
                "{}/{} page(s) re-authored; the PPTX was re-exported once with every change.",
                edited.len(),
                pages.len()
            )),
        );
    } else {
        result.insert(
            "detail".to_string(),
            Value::String("no page accepted the edit".to_string()),
        );
    }
    Value::Object(result)
}

pub fn parse_patch_slides_args(fn_args: &Value) -> Value {
    let task_id = s(fn_args.get("task_id")).trim().to_string();
    let ops = fn_args.get("ops").and_then(Value::as_array);
    let page = as_i64(fn_args.get("page")).unwrap_or(0);
    if task_id.is_empty() || ops.is_none_or(Vec::is_empty) || page < 1 {
        return json!({
            "valid": false,
            "result": {
                "ok": false,
                "detail": "task_id, page (1-based) and a non-empty ops array are required",
            },
            "badge": "failed",
        });
    }
    let mut names: Vec<String> = ops
        .unwrap()
        .iter()
        .filter_map(|o| o.as_object())
        .map(|o| s(o.get("op")))
        .filter(|op| !op.is_empty())
        .collect();
    names.sort();
    names.dedup();
    let summary = truncate_chars(&format!("page {page}: {}", names.join(",")), 400);
    json!({
        "valid": true,
        "task_id": task_id,
        "page": page,
        "summary": summary,
    })
}

pub fn parse_restyle_slides_args(fn_args: &Value) -> Value {
    let task_id = s(fn_args.get("task_id")).trim().to_string();
    let theme_id = s(fn_args.get("theme_id")).trim().to_string();
    let colors = fn_args.get("colors");
    let fonts = fn_args.get("fonts");
    if task_id.is_empty() || (theme_id.is_empty() && !truthy(colors) && !truthy(fonts)) {
        return json!({
            "valid": false,
            "result": {
                "ok": false,
                "detail": "task_id plus at least one of theme_id / colors / fonts is required",
            },
            "badge": "failed",
        });
    }
    let summary_src = if !theme_id.is_empty() {
        theme_id.clone()
    } else if truthy(colors) {
        s(colors)
    } else if truthy(fonts) {
        s(fonts)
    } else {
        String::new()
    };
    json!({
        "valid": true,
        "task_id": task_id,
        "theme_id": theme_id,
        "summary": truncate_chars(&summary_src, 400),
    })
}

pub fn parse_revert_slides_args(fn_args: &Value) -> Value {
    let task_id = s(fn_args.get("task_id")).trim().to_string();
    let version = as_i64(fn_args.get("version")).unwrap_or(0);
    if task_id.is_empty() || version < 1 {
        return json!({
            "valid": false,
            "result": {
                "ok": false,
                "detail": "task_id and version (1-based snapshot number) are required",
            },
            "badge": "failed",
        });
    }
    json!({"valid": true, "task_id": task_id, "version": version})
}

pub fn decorate_slides_mutation_result(
    op_kind: &str,
    res: &Value,
    task_id: &str,
    versions: &[Value],
    page: Option<i64>,
    version: Option<i64>,
) -> Value {
    let mut obj = res.as_object().cloned().unwrap_or_default();
    obj.insert(
        "versions".to_string(),
        Value::Array(versions.iter().take(8).cloned().collect()),
    );
    obj.insert("task_id".to_string(), Value::String(task_id.to_string()));
    obj.insert(
        "download".to_string(),
        Value::String(format!("/api/v4/slides/{task_id}/file")),
    );
    if let Some(p) = page {
        obj.insert(
            "preview_url".to_string(),
            Value::String(format!("/api/v4/slides/{task_id}/pages/{p}.png")),
        );
    }
    let ok = truthy(obj.get("ok"));
    if ok {
        match op_kind {
            "patch" => {
                obj.insert(
                    "note".to_string(),
                    Value::String(
                        "Patch applied deterministically (no LLM). changes[] lists every mutation \
                         with before/after — narrate them to the user verbatim."
                            .to_string(),
                    ),
                );
            }
            "restyle" => {
                obj.insert(
                    "note".to_string(),
                    Value::String(
                        "Deck restyled deterministically (no LLM); every page was re-rendered and \
                         the PPTX re-exported."
                            .to_string(),
                    ),
                );
            }
            "revert" => {
                let v = version.unwrap_or(0);
                let summary_raw = s(obj.get("summary"));
                let summary = if summary_raw.is_empty() {
                    "that edit"
                } else {
                    summary_raw.as_str()
                };
                obj.insert(
                    "note".to_string(),
                    Value::String(format!(
                        "Restored the snapshot v{v} taken before \u{201c}{summary}\u{201d}. \
                         Every page was re-rendered and the PPTX re-exported."
                    )),
                );
            }
            _ => {}
        }
    }
    json!({
        "result": Value::Object(obj),
        "badge": if ok { "edited" } else { "failed" },
    })
}

pub fn parse_revert_video_args(fn_args: &Value) -> Value {
    let task_id = s(fn_args.get("task_id")).trim().to_string();
    let scene_ref = s(fn_args.get("scene")).trim().to_string();
    let version = as_i64(fn_args.get("version")).unwrap_or(0);
    if task_id.is_empty() || scene_ref.is_empty() || version < 1 {
        return json!({
            "valid": false,
            "result": {
                "ok": false,
                "detail": "task_id, scene and version (1-based snapshot number) are required",
            },
            "badge": "failed",
        });
    }
    json!({
        "valid": true,
        "task_id": task_id,
        "scene_ref": scene_ref,
        "version": version,
    })
}

pub fn parse_edit_video_args(fn_args: &Value) -> Value {
    let task_id = s(fn_args.get("task_id")).trim().to_string();
    let scene_ref = s(fn_args.get("scene")).trim().to_string();
    let instruction = s(fn_args.get("instruction")).trim().to_string();
    let model = s(fn_args.get("model")).trim().to_string();
    let op_raw = s(fn_args.get("op")).trim().to_string();
    let op = match op_raw.as_str() {
        "rewrite" | "set_narration" | "set_subtitle_style" | "swap_asset" => op_raw,
        _ => "rewrite".to_string(),
    };
    let style = if op == "swap_asset" {
        let kind_raw = s(fn_args.get("asset_kind"));
        let kind = if kind_raw.is_empty() {
            "stock".to_string()
        } else {
            kind_raw
        };
        json!({"kind": kind, "target": s(fn_args.get("target"))})
    } else if let Some(obj) = fn_args.get("style").and_then(Value::as_object) {
        Value::Object(obj.clone())
    } else {
        Value::Null
    };
    let job_level = op == "set_subtitle_style";
    if task_id.is_empty() || (!job_level && scene_ref.is_empty()) || instruction.is_empty() {
        return json!({
            "valid": false,
            "result": {
                "ok": false,
                "detail": "task_id, scene (for scene-level ops) and instruction are required",
            },
            "badge": "failed",
        });
    }
    if job_level && !truthy(Some(&style)) {
        return json!({
            "valid": false,
            "result": {
                "ok": false,
                "detail": "set_subtitle_style needs a style object (font_scale/font_px/margin_v/outline/font_name)",
            },
            "badge": "failed",
        });
    }
    let lang = if s(fn_args.get("lang")) == "en" {
        "en"
    } else {
        "zh"
    };
    json!({
        "valid": true,
        "task_id": task_id,
        "scene_ref": scene_ref,
        "instruction": instruction,
        "instruction_clipped": truncate_chars(&instruction, 2000),
        "model": model,
        "op": op,
        "style": style,
        "job_level": job_level,
        "lang": lang,
    })
}

#[allow(clippy::too_many_arguments)]
pub fn build_video_revision_error(
    kind: &str,
    error: &str,
    has_workdir: bool,
    task_id: &str,
    scene_ref: &str,
    scene_id: &str,
    scenes: &[Value],
    has_composition: bool,
) -> Value {
    if error == "not_done" {
        let verb = if kind == "revert" {
            "revert"
        } else {
            "edit it"
        };
        return json!({
            "error": true,
            "result": {"ok": false, "detail": format!("the video job is still running — {verb} when it finishes")},
            "badge": "failed",
        });
    }
    if !error.is_empty() || !has_workdir {
        return json!({
            "error": true,
            "result": {"ok": false, "detail": format!("no finished video job found for task {task_id}")},
            "badge": "failed",
        });
    }
    if scene_id.is_empty() {
        let detail = if kind == "revert" {
            format!("scene '{scene_ref}' not found")
        } else {
            let known: Vec<String> = scenes.iter().take(12).map(|sc| s(sc.get("id"))).collect();
            let joined = known.join(", ");
            let known_text = if joined.is_empty() {
                "none"
            } else {
                joined.as_str()
            };
            format!("scene '{scene_ref}' not found; this job has: {known_text}")
        };
        return json!({
            "error": true,
            "result": {"ok": false, "detail": detail},
            "badge": "failed",
        });
    }
    if kind == "edit" && !has_composition {
        return json!({
            "error": true,
            "result": {"ok": false, "detail": format!("scene {scene_id} has no composition to edit")},
            "badge": "failed",
        });
    }
    json!({"error": false})
}

pub fn build_produce_research_result(
    tid: &str,
    direction: &str,
    lang: &str,
    n_ideas: i64,
    deduped: bool,
) -> Value {
    json!({
        "result": {
            "ok": true,
            "task_id": tid,
            "direction": direction,
            "lang": lang,
            "n_ideas": n_ideas,
            "deduped": deduped,
            "poll": format!("/api/v4/tasks/{tid}"),
            "note": "Research is running in the background: the literature corpus is harvested and surveyed first, then ideas are scored against it.",
        },
        "badge": if deduped { "running" } else { "queued" },
    })
}

pub fn rpc_work_unit_ref(payload: &Value) -> Result<Value, RpcError> {
    let result = payload.get("result").unwrap_or(&Value::Null);
    let fn_name = s(payload.get("fn_name"));
    Ok(work_unit_ref(result, &fn_name))
}

pub fn rpc_motion_video_badge(payload: &Value) -> Result<Value, RpcError> {
    let fn_name = s(payload.get("fn_name"));
    let result = payload.get("result").unwrap_or(&Value::Null);
    Ok(Value::String(motion_video_badge(&fn_name, result)))
}

pub fn rpc_parse_produce_video_args(payload: &Value) -> Result<Value, RpcError> {
    let fn_args = payload.get("fn_args").unwrap_or(&Value::Null);
    Ok(parse_produce_video_args(fn_args))
}

pub fn rpc_build_produce_video_result(payload: &Value) -> Result<Value, RpcError> {
    let job_id = s(payload.get("job_id"));
    let parsed = payload.get("parsed").unwrap_or(&Value::Null);
    let creative_mode = payload.get("creative_mode").unwrap_or(&Value::Null);
    Ok(build_produce_video_result(&job_id, parsed, creative_mode))
}

pub fn rpc_parse_produce_report_args(payload: &Value) -> Result<Value, RpcError> {
    Ok(parse_produce_report_args(
        payload.get("fn_args").unwrap_or(&Value::Null),
    ))
}

pub fn rpc_build_produce_report_result(payload: &Value) -> Result<Value, RpcError> {
    Ok(build_produce_report_result(
        &s(payload.get("tid")),
        &s(payload.get("topic")),
        &s(payload.get("lang")),
        &s(payload.get("depth")),
        truthy(payload.get("deduped")),
    ))
}

pub fn rpc_parse_produce_slides_args(payload: &Value) -> Result<Value, RpcError> {
    Ok(parse_produce_slides_args(
        payload.get("fn_args").unwrap_or(&Value::Null),
    ))
}

pub fn rpc_build_produce_slides_result(payload: &Value) -> Result<Value, RpcError> {
    Ok(build_produce_slides_result(
        &s(payload.get("tid")),
        payload.get("parsed").unwrap_or(&Value::Null),
        payload.get("creative_mode").unwrap_or(&Value::Null),
        truthy(payload.get("deduped")),
    ))
}

pub fn rpc_parse_edit_slides_args(payload: &Value) -> Result<Value, RpcError> {
    Ok(parse_edit_slides_args(
        payload.get("fn_args").unwrap_or(&Value::Null),
    ))
}

pub fn rpc_build_batch_edit_slides_result(payload: &Value) -> Result<Value, RpcError> {
    let task_id = s(payload.get("task_id"));
    let pages: Vec<i64> = payload
        .get("pages")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(|v| as_i64(Some(v))).collect())
        .unwrap_or_default();
    let outcomes = payload
        .get("outcomes")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    Ok(build_batch_edit_slides_result(&task_id, &pages, &outcomes))
}

pub fn rpc_parse_patch_slides_args(payload: &Value) -> Result<Value, RpcError> {
    Ok(parse_patch_slides_args(
        payload.get("fn_args").unwrap_or(&Value::Null),
    ))
}

pub fn rpc_parse_restyle_slides_args(payload: &Value) -> Result<Value, RpcError> {
    Ok(parse_restyle_slides_args(
        payload.get("fn_args").unwrap_or(&Value::Null),
    ))
}

pub fn rpc_parse_revert_slides_args(payload: &Value) -> Result<Value, RpcError> {
    Ok(parse_revert_slides_args(
        payload.get("fn_args").unwrap_or(&Value::Null),
    ))
}

pub fn rpc_decorate_slides_mutation_result(payload: &Value) -> Result<Value, RpcError> {
    let op_kind = s(payload.get("op_kind"));
    let res = payload.get("res").unwrap_or(&Value::Null);
    let task_id = s(payload.get("task_id"));
    let versions = payload
        .get("versions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let page = as_i64(payload.get("page"));
    let version = as_i64(payload.get("version"));
    Ok(decorate_slides_mutation_result(
        &op_kind, res, &task_id, &versions, page, version,
    ))
}

pub fn rpc_parse_revert_video_args(payload: &Value) -> Result<Value, RpcError> {
    Ok(parse_revert_video_args(
        payload.get("fn_args").unwrap_or(&Value::Null),
    ))
}

pub fn rpc_parse_edit_video_args(payload: &Value) -> Result<Value, RpcError> {
    Ok(parse_edit_video_args(
        payload.get("fn_args").unwrap_or(&Value::Null),
    ))
}

pub fn rpc_build_video_revision_error(payload: &Value) -> Result<Value, RpcError> {
    let scenes = payload
        .get("scenes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    Ok(build_video_revision_error(
        &s(payload.get("kind")),
        &s(payload.get("error")),
        truthy(payload.get("has_workdir")),
        &s(payload.get("task_id")),
        &s(payload.get("scene_ref")),
        &s(payload.get("scene_id")),
        &scenes,
        truthy(payload.get("has_composition")),
    ))
}

pub fn rpc_build_produce_research_result(payload: &Value) -> Result<Value, RpcError> {
    Ok(build_produce_research_result(
        &s(payload.get("tid")),
        &s(payload.get("direction")),
        &s(payload.get("lang")),
        as_i64(payload.get("n_ideas")).unwrap_or(0),
        truthy(payload.get("deduped")),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn produce_video_args_and_result() {
        let bad = parse_produce_video_args(&json!({"topic": "  "}));
        assert_eq!(bad["valid"], false);
        let ok = parse_produce_video_args(
            &json!({"topic": "AI", "aspect": "1920x1080", "lang": "en", "max_scenes": 99, "review_storyboard": true}),
        );
        assert_eq!(ok["valid"], true);
        assert_eq!(ok["width"], 1920);
        assert_eq!(ok["height"], 1080);
        assert_eq!(ok["max_scenes"], 12);
        let built = build_produce_video_result("job1", &ok, &json!("authored"));
        assert_eq!(built["badge"], "queued");
        assert!(built["result"]["note"]
            .as_str()
            .unwrap()
            .contains("pauses once"));
    }

    #[test]
    fn work_unit_ref_and_slides_batch() {
        assert_eq!(
            work_unit_ref(&json!({"ok": true, "task_id": "t1"}), "produce_slides"),
            json!({"workUnitRef": {"taskId": "t1", "kind": "slides-deck"}})
        );
        assert_eq!(
            work_unit_ref(&json!({"ok": false, "task_id": "t1"}), "produce_slides"),
            Value::Null
        );
        let parsed = parse_edit_slides_args(
            &json!({"task_id": "t1", "instruction": "fix", "pages": [2, 1, 2, 0]}),
        );
        assert_eq!(parsed["pages"], json!([2, 1]));
    }
}
