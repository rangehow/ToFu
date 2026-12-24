use crate::common::{py_float_str, py_round, py_str, py_str_or_empty};
use crate::slides::pptd::py_repr_str;
use regex::Regex;
use serde_json::{json, Value};
use std::sync::OnceLock;

use super::template::{on_screen_capacity, scene_on_screen, CAPTION_FONT_PX, MIN_FONT_PX};

pub const NARRATION_CHARS_PER_SECOND: f64 = 4.2;

fn html_comment_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?s)<!--.*?-->").expect("valid regex"))
}

fn js_block_comment_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?s)/\*.*?\*/").expect("valid regex"))
}

fn comp_id_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"data-composition-id="([^"]+)""#).expect("valid regex"))
}

fn duration_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"data-duration="([0-9.]+)""#).expect("valid regex"))
}

fn width_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"data-width="(\d+)""#).expect("valid regex"))
}

fn height_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"data-height="(\d+)""#).expect("valid regex"))
}

fn paused_tl_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"gsap\.timeline\(\s*\{[^}]*paused\s*:\s*true").expect("valid regex")
    })
}

fn banned_rules() -> &'static [(Regex, &'static str)] {
    static RULES: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
    RULES.get_or_init(|| {
        vec![
            (
                Regex::new(r"\bDate\.now\s*\(").expect("valid regex"),
                "Date.now() (render-time clock)",
            ),
            (
                Regex::new(r"\bperformance\.now\s*\(").expect("valid regex"),
                "performance.now() (render-time clock)",
            ),
            (
                Regex::new(r"\bMath\.random\s*\(").expect("valid regex"),
                "Math.random() (unseeded randomness)",
            ),
            (
                Regex::new(r"repeat\s*:\s*-1").expect("valid regex"),
                "repeat: -1 (infinite loop breaks seek)",
            ),
            (
                Regex::new(r"\brequestAnimationFrame\s*\(").expect("valid regex"),
                "requestAnimationFrame (frame-chained state)",
            ),
            (
                Regex::new(r"\bsetInterval\s*\(").expect("valid regex"),
                "setInterval (wall-clock state)",
            ),
        ]
    })
}

fn script_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?is)<script\b.*?</script>").expect("valid regex"))
}

fn style_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?is)<style\b.*?</style>").expect("valid regex"))
}

fn between_tags_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r">([^<>]+)<").expect("valid regex"))
}

fn entity_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"&[a-zA-Z#0-9]+;").expect("valid regex"))
}

fn ffmpeg_video_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"Stream .*Video: (\w+).*?(\d{2,5})x(\d{2,5}).*?([0-9.]+) fps")
            .expect("valid regex")
    })
}

fn ffmpeg_audio_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"Stream .*Audio: (\w+)").expect("valid regex"))
}

fn ffmpeg_dur_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"Duration: (\d+):(\d+):(\d+\.\d+)").expect("valid regex"))
}

fn parse_num(v: Option<&Value>) -> Option<f64> {
    match v {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok(),
        Some(Value::Bool(true)) => Some(1.0),
        Some(Value::Bool(false)) => Some(0.0),
        _ => None,
    }
}

pub fn check_scene_budget(
    scenes: &Value,
    width: i64,
    height: i64,
    max_scene_s: f64,
    chars_per_second: f64,
    narration: bool,
) -> Vec<String> {
    let Some(arr) = scenes.as_array().filter(|a| !a.is_empty()) else {
        return vec!["scenes must be a non-empty list".to_string()];
    };
    let mut errors = Vec::new();
    let capacity = on_screen_capacity(width, height, MIN_FONT_PX) as usize;
    let caption_cap = on_screen_capacity(width, height, CAPTION_FONT_PX) as usize;

    for (i, sc) in arr.iter().enumerate() {
        let label = sc
            .as_object()
            .and_then(|m| m.get("id"))
            .map(py_str)
            .unwrap_or_else(|| format!("#{}", i + 1));
        if !sc.is_object() {
            errors.push(format!("scene {label}: not an object"));
            continue;
        }
        let (Some(start), Some(end)) = (parse_num(sc.get("start")), parse_num(sc.get("end")))
        else {
            continue;
        };
        if end <= start {
            continue;
        }
        let dur = end - start;
        if dur >= max_scene_s - 1e-6 {
            errors.push(format!(
                "scene {label}: duration {dur:.3}s is saturated at the {}s ceiling — the storyboard was clamped instead of re-cut; split this beat or shorten its text",
                py_float_str(max_scene_s)
            ));
        }

        let caption = scene_on_screen(sc);
        let spoken_text = py_str_or_empty(sc.get("text")).trim().to_string();
        let cap_len = caption.chars().count();
        if caption.is_empty() {
            errors.push(format!(
                "scene {label}: no on_screen caption (and no text to fall back to)"
            ));
        } else if cap_len > capacity {
            errors.push(format!(
                "scene {label}: on_screen caption is {cap_len} chars but only {capacity} fit a {width}x{height} frame at {MIN_FONT_PX}px — write a caption, do not paste the narration"
            ));
        } else if caption == spoken_text && cap_len > caption_cap {
            errors.push(format!(
                "scene {label}: on_screen duplicates the narration verbatim ({cap_len} chars, over the {caption_cap}-char caption budget at {CAPTION_FONT_PX}px) — captions must condense the beat, not repeat it"
            ));
        }

        let is_spoken = sc.get("spoken").and_then(Value::as_bool).unwrap_or(true);
        if narration && is_spoken {
            let spoken = py_str_or_empty(sc.get("text"));
            let need = if chars_per_second > 0.0 {
                (spoken.chars().count() as f64) / chars_per_second
            } else {
                0.0
            };
            if need > dur + 0.5 {
                errors.push(format!(
                    "scene {label}: narration needs ~{need:.1}s at {} chars/s but the scene is only {dur:.1}s — the film would stretch to fit",
                    py_float_str(chars_per_second)
                ));
            }
        }
    }
    errors
}

pub fn check_storyboard(scenes: &Value, span: [f64; 2], tol: f64) -> Vec<String> {
    let Some(arr) = scenes.as_array().filter(|a| !a.is_empty()) else {
        return vec!["scenes must be a non-empty list".to_string()];
    };
    let mut errors = Vec::new();
    let span_start = span[0];
    let span_end = span[1];
    let span_dur = span_end - span_start;
    let mut total = 0.0f64;
    let mut prev_end: Option<f64> = None;

    for (i, sc) in arr.iter().enumerate() {
        let label = sc
            .as_object()
            .and_then(|m| m.get("id"))
            .map(py_str)
            .unwrap_or_else(|| format!("#{}", i + 1));
        let Some(obj) = sc.as_object() else {
            errors.push(format!("scene {label}: not an object"));
            continue;
        };
        for key in ["id", "start", "end", "text"] {
            if !obj.contains_key(key) {
                errors.push(format!("scene {label}: missing field {}", py_repr_str(key)));
            }
        }
        let (Some(start), Some(end)) = (parse_num(obj.get("start")), parse_num(obj.get("end")))
        else {
            errors.push(format!(
                "scene {label}: start/end must be numbers (seconds)"
            ));
            continue;
        };
        if end <= start {
            errors.push(format!(
                "scene {label}: end ({end:.3}) must be after start ({start:.3})"
            ));
            continue;
        }
        if py_str_or_empty(obj.get("text")).trim().is_empty() {
            errors.push(format!("scene {label}: text is empty"));
        }
        if let Some(pe) = prev_end {
            if (start - pe).abs() > tol {
                let kind = if start > pe { "gap" } else { "overlap" };
                errors.push(format!(
                    "scene {label}: {kind} vs previous scene (prev end {pe:.3}, this start {start:.3})"
                ));
            }
        }
        prev_end = Some(end);
        total += end - start;
    }

    if let Some(first) = arr.first().and_then(Value::as_object) {
        if let Some(fs) = parse_num(first.get("start")) {
            if (fs - span_start).abs() > tol {
                errors.push(format!(
                    "first scene starts at {fs:.3} but SRT starts at {span_start:.3} (tol {}s)",
                    py_float_str(tol)
                ));
            }
        }
    }
    if let Some(last) = arr.last().and_then(Value::as_object) {
        if let Some(le) = parse_num(last.get("end")) {
            if (le - span_end).abs() > tol {
                errors.push(format!(
                    "last scene ends at {le:.3} but SRT ends at {span_end:.3} (tol {}s)",
                    py_float_str(tol)
                ));
            }
        }
    }
    if prev_end.is_some() && (total - span_dur).abs() > tol {
        errors.push(format!(
            "scene durations sum to {total:.3}s but SRT span is {span_dur:.3}s (tol {}s)",
            py_float_str(tol)
        ));
    }
    errors
}

pub fn check_composition_html(html: &str) -> Vec<String> {
    if html.trim().is_empty() {
        return vec!["composition HTML is empty".to_string()];
    }
    let no_html_c = html_comment_re().replace_all(html, "");
    let code = js_block_comment_re().replace_all(&no_html_c, "");

    let mut errors = Vec::new();
    let comp = comp_id_re().captures(&code);
    if comp.is_none() {
        errors.push("missing data-composition-id on the composition root".to_string());
    }
    if !duration_re().is_match(&code) {
        errors.push("missing data-duration on the composition root".to_string());
    }
    if !width_re().is_match(&code) || !height_re().is_match(&code) {
        errors.push(
            "missing data-width / data-height on the composition root (the root must be explicitly sized)"
                .to_string(),
        );
    }

    if let Some(cap) = comp {
        let cid = &cap[1];
        if !code.contains("__timelines") {
            errors.push("no window.__timelines registration found".to_string());
        } else {
            let pat = format!(
                r#"window\.__timelines\[\s*['"]{}['"]\s*\]"#,
                regex::escape(cid)
            );
            let ok = Regex::new(&pat).is_ok_and(|re| re.is_match(&code));
            if !ok {
                errors.push(format!(
                    "window.__timelines key must equal data-composition-id ({})",
                    py_repr_str(cid)
                ));
            }
        }
    }
    if code.contains("gsap.") && !paused_tl_re().is_match(&code) {
        errors.push("GSAP timeline must be created with { paused: true }".to_string());
    }
    for (rx, label) in banned_rules() {
        if rx.is_match(&code) {
            errors.push(format!("determinism violation: {label}"));
        }
    }
    errors
}

pub fn visible_text(html: &str) -> Vec<String> {
    let no_script = script_re().replace_all(html, " ");
    let body = style_re().replace_all(&no_script, " ");
    let mut out = Vec::new();
    for cap in between_tags_re().captures_iter(&body) {
        let chunk = &cap[1];
        let text = entity_re().replace_all(chunk, " ").trim().to_string();
        if !text.is_empty() {
            out.push(text);
        }
    }
    out
}

fn is_cjk(c: char) -> bool {
    ('\u{4e00}'..='\u{9fff}').contains(&c)
}

pub fn check_text_fidelity(html: &str, scene: &Value) -> Vec<String> {
    if html.is_empty() {
        return Vec::new();
    }
    let source = if scene.is_object() {
        ["text", "on_screen", "visual"]
            .iter()
            .map(|k| py_str_or_empty(scene.get(*k)))
            .collect::<String>()
    } else {
        String::new()
    };
    let mut errors = Vec::new();
    for s in visible_text(html) {
        let chars: Vec<char> = s.chars().collect();
        if !chars.iter().any(|&c| is_cjk(c)) {
            continue;
        }
        for idx in 0..chars.len().saturating_sub(1) {
            if is_cjk(chars[idx]) && chars[idx] == chars[idx + 1] {
                let mut pair = String::with_capacity(8);
                pair.push(chars[idx]);
                pair.push(chars[idx + 1]);
                if source.contains(&pair) {
                    continue;
                }
                let lo = idx.saturating_sub(8);
                let hi = (idx + 10).min(chars.len());
                let context: String = chars[lo..hi].iter().collect();
                errors.push(format!(
                    "on-frame text corrupts the source: {} is doubled in \"{context}\" but appears nowhere doubled in this scene's narration/caption/art-direction — fix the typo",
                    py_repr_str(&pair)
                ));
                break;
            }
        }
    }
    errors
}

pub fn parse_ffprobe_json(stdout: &str, allow_audio_only: bool) -> Option<Value> {
    let data: Value = serde_json::from_str(stdout).ok()?;
    let mut info = serde_json::Map::new();
    info.insert("has_audio".to_string(), json!(false));
    let mut audio_duration: Option<Value> = None;

    if let Some(streams) = data.get("streams").and_then(Value::as_array) {
        for st in streams {
            let attached = st
                .get("disposition")
                .and_then(|d| d.get("attached_pic"))
                .and_then(Value::as_i64)
                .unwrap_or(0);
            if attached != 0 {
                continue;
            }
            match st.get("codec_type").and_then(Value::as_str) {
                Some("video") => {
                    info.insert(
                        "codec".to_string(),
                        json!(st.get("codec_name").and_then(Value::as_str).unwrap_or("")),
                    );
                    info.insert(
                        "width".to_string(),
                        json!(st.get("width").and_then(Value::as_i64).unwrap_or(0)),
                    );
                    info.insert(
                        "height".to_string(),
                        json!(st.get("height").and_then(Value::as_i64).unwrap_or(0)),
                    );
                    let rate = st
                        .get("r_frame_rate")
                        .and_then(Value::as_str)
                        .unwrap_or("0/1");
                    let fps = rate
                        .split_once('/')
                        .and_then(|(a, b)| {
                            let n = a.parse::<f64>().ok()?;
                            let d = b.parse::<f64>().ok()?;
                            if d != 0.0 {
                                Some(py_round(n / d, 3))
                            } else {
                                Some(0.0)
                            }
                        })
                        .unwrap_or(0.0);
                    info.insert("fps".to_string(), json!(fps));
                    if let Some(dur) = parse_num(st.get("duration")) {
                        info.insert("duration".to_string(), json!(dur));
                    }
                }
                Some("audio") => {
                    if info.get("has_audio") != Some(&json!(true)) {
                        info.insert(
                            "audio_codec".to_string(),
                            json!(st.get("codec_name").and_then(Value::as_str).unwrap_or("")),
                        );
                        audio_duration = st.get("duration").cloned();
                    }
                    info.insert("has_audio".to_string(), json!(true));
                }
                _ => {}
            }
        }
    }
    if !info.contains_key("codec")
        && info.get("has_audio") == Some(&json!(true))
        && allow_audio_only
    {
        info.insert("codec".to_string(), json!(""));
        info.insert("width".to_string(), json!(0));
        info.insert("height".to_string(), json!(0));
        info.insert("fps".to_string(), json!(0.0));
        if let Some(dur) = parse_num(audio_duration.as_ref()) {
            info.insert("duration".to_string(), json!(dur));
        }
    }
    if info.contains_key("codec") && !info.contains_key("duration") {
        if let Some(dur) = parse_num(data.get("format").and_then(|f| f.get("duration"))) {
            info.insert("duration".to_string(), json!(dur));
        }
    }
    if info.contains_key("codec") {
        Some(Value::Object(info))
    } else {
        None
    }
}

pub fn parse_ffmpeg_probe_output(blob: &str, allow_audio_only: bool) -> Option<Value> {
    let v = ffmpeg_video_re().captures(blob);
    let audio = ffmpeg_audio_re().captures(blob);
    let mut info = serde_json::Map::new();
    if let Some(vc) = v {
        info.insert("codec".to_string(), json!(&vc[1]));
        info.insert(
            "width".to_string(),
            json!(vc[2].parse::<i64>().unwrap_or(0)),
        );
        info.insert(
            "height".to_string(),
            json!(vc[3].parse::<i64>().unwrap_or(0)),
        );
        info.insert(
            "fps".to_string(),
            json!(vc[4].parse::<f64>().unwrap_or(0.0)),
        );
        info.insert("has_audio".to_string(), json!(audio.is_some()));
    } else if audio.is_some() && allow_audio_only {
        info.insert("codec".to_string(), json!(""));
        info.insert("width".to_string(), json!(0));
        info.insert("height".to_string(), json!(0));
        info.insert("fps".to_string(), json!(0.0));
        info.insert("has_audio".to_string(), json!(true));
    } else {
        return None;
    }
    if let Some(ac) = audio {
        info.insert("audio_codec".to_string(), json!(&ac[1]));
    }
    if let Some(dc) = ffmpeg_dur_re().captures(blob) {
        let h = dc[1].parse::<i64>().unwrap_or(0) as f64;
        let m = dc[2].parse::<i64>().unwrap_or(0) as f64;
        let s = dc[3].parse::<f64>().unwrap_or(0.0);
        info.insert("duration".to_string(), json!(h * 3600.0 + m * 60.0 + s));
    }
    Some(Value::Object(info))
}

pub fn verify_spec(
    probe: &Value,
    width: i64,
    height: i64,
    fps: f64,
    duration: f64,
    tol: f64,
    require_silent: bool,
) -> Vec<String> {
    let Some(obj) = probe.as_object().filter(|m| !m.is_empty()) else {
        return vec!["probe failed (no media info)".to_string()];
    };
    let mut errors = Vec::new();
    let pw = obj.get("width").and_then(Value::as_i64);
    let ph = obj.get("height").and_then(Value::as_i64);
    if pw != Some(width) || ph != Some(height) {
        let w_s = obj
            .get("width")
            .map(py_str)
            .unwrap_or_else(|| "None".to_string());
        let h_s = obj
            .get("height")
            .map(py_str)
            .unwrap_or_else(|| "None".to_string());
        errors.push(format!(
            "resolution {w_s}x{h_s} != expected {width}x{height}"
        ));
    }
    let got_fps = parse_num(obj.get("fps")).unwrap_or(0.0);
    if !got_fps.is_finite() || !fps.is_finite() || (got_fps - fps).abs() > 0.6 {
        errors.push(format!(
            "fps {} != expected {}",
            py_float_str(got_fps),
            py_float_str(fps)
        ));
    }
    let got_dur = parse_num(obj.get("duration")).unwrap_or(0.0);
    if !got_dur.is_finite() || !duration.is_finite() || (got_dur - duration).abs() > tol {
        errors.push(format!(
            "duration {got_dur:.3}s != expected {duration:.3}s (tol {}s)",
            py_float_str(tol)
        ));
    }
    if require_silent && obj.get("has_audio").and_then(Value::as_bool) == Some(true) {
        errors.push(
            "scene MP4 has an audio track (scenes must be silent; narration is muxed at concat time)"
                .to_string(),
        );
    }
    errors
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_scene_budget_and_storyboard_flag_clamping_gaps_overlaps_and_narration_overflow() {
        let scenes = json!([
            {
                "id": "s1",
                "start": 0.0,
                "end": 12.0,
                "text": "这是一段很长的口播内容用于测试超过场景预算的情况并且完全复制到了屏幕字幕里所以会触发预算报警",
                "on_screen": "这是一段很长的口播内容用于测试超过场景预算的情况并且完全复制到了屏幕字幕里所以会触发预算报警"
            },
            {
                "id": "s2",
                "start": 13.0,
                "end": 14.0,
                "text": "这段口播需要超过三秒但画面只有一秒肯定撑爆时间轴",
                "on_screen": "短标题"
            }
        ]);
        let budget = check_scene_budget(&scenes, 1080, 1440, 12.0, 4.2, true);
        let budget_joined = budget.join("\n");
        assert!(
            budget_joined.contains("saturated at the 12.0s ceiling"),
            "{budget_joined}"
        );
        assert!(
            budget_joined.contains("narration needs ~"),
            "{budget_joined}"
        );

        let sb = check_storyboard(&scenes, [0.0, 15.0], 0.05);
        let sb_joined = sb.join("\n");
        assert!(sb_joined.contains("gap vs previous scene"), "{sb_joined}");
        assert!(
            sb_joined.contains("last scene ends at 14.000"),
            "{sb_joined}"
        );
        assert!(
            sb_joined.contains("scene durations sum to 13.000s"),
            "{sb_joined}"
        );
    }

    #[test]
    fn check_composition_html_text_fidelity_and_ffprobe_verify_spec_enforce_determinism() {
        let good_html = r#"<div data-composition-id="main" data-duration="4.5" data-width="1080" data-height="1920">
            <style>.x { color: red; }</style>
            <h1>模型提速 3 倍</h1>
            <script>
              /* Math.random() inside block comment is ignored */
              const tl = gsap.timeline({ paused: true });
              window.__timelines['main'] = tl;
            </script>
        </div>"#;
        assert!(check_composition_html(good_html).is_empty());
        assert_eq!(visible_text(good_html), vec!["模型提速 3 倍"]);

        let bad_html = r#"<div data-composition-id="scene-1" data-duration="4">
            <p>模型提速速 3 倍</p>
            <script>
              const tl = gsap.timeline({ repeat: -1 });
              window.__timelines['other'] = tl;
              const x = Date.now() + Math.random();
            </script>
        </div>"#;
        let html_errs = check_composition_html(bad_html).join("\n");
        assert!(
            html_errs.contains("missing data-width / data-height"),
            "{html_errs}"
        );
        assert!(
            html_errs.contains("window.__timelines key must equal"),
            "{html_errs}"
        );
        assert!(html_errs.contains("paused: true"), "{html_errs}");
        assert!(html_errs.contains("Date.now()"), "{html_errs}");
        assert!(html_errs.contains("Math.random()"), "{html_errs}");
        assert!(html_errs.contains("repeat: -1"), "{html_errs}");

        // Doubled CJK typo absent from scene source is caught.
        let fidelity = check_text_fidelity(
            bad_html,
            &json!({"text": "模型提速 3 倍", "on_screen": "提速 3 倍"}),
        );
        assert_eq!(fidelity.len(), 1);
        assert!(fidelity[0].contains("'速速'"), "{}", fidelity[0]);

        // ffprobe JSON parsing + spec verification.
        let ffprobe = r#"{
            "streams": [
                {"codec_type": "video", "codec_name": "h264", "width": 1080, "height": 1920, "r_frame_rate": "30000/1001", "duration": "4.5"},
                {"codec_type": "audio", "codec_name": "aac", "duration": "4.5"}
            ]
        }"#;
        let probed = parse_ffprobe_json(ffprobe, false).expect("parsed probe");
        assert_eq!(probed["width"], json!(1080));
        assert_eq!(probed["has_audio"], json!(true));
        let spec_errs = verify_spec(&probed, 1080, 1920, 30.0, 4.5, 0.2, true);
        assert_eq!(spec_errs.len(), 1);
        assert!(
            spec_errs[0].contains("scene MP4 has an audio track"),
            "{spec_errs:?}"
        );
    }
}
