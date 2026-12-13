//! Pure-domain engine helpers (port of `packages/tofu-media-studio/src` pure sections).

use std::collections::HashSet;
use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::common::{as_finite_f64, py_str_or_empty, RpcError};
use crate::motion::audio::{
    manifest_request_contract, scene_text_sha256, DEFAULT_TAIL_PAD, MAX_NARRATION_DISK_BYTES,
    MAX_SCENE_AUDIO_BYTES, NARRATION_MANIFEST_VERSION,
};
use crate::motion::creative_plan::normalise_film_plan;
use crate::motion::gates::check_storyboard;
use crate::motion::shot_recipes::shot_contract_errors;
use crate::motion::srt::format_timestamp;

static SCENE_MEDIA_SRC_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)src="([^"]+?\.(?:png|jpe?g|webp|gif|mp4|webm))""#).expect("valid regex")
});
static REMOTE_PREFIX_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:https?://|data:|//)").expect("valid regex"));
static JSON_ARRAY_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)\[[\s\S]*\]").expect("valid regex"));

fn is_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|x| x != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

/// Projected phase list for a motion job (P-UX2 stepper vocabulary).
pub fn plan_phases(task: &Value) -> Vec<String> {
    let mut phases: Vec<String> = Vec::new();
    let topic = py_str_or_empty(task.get("topic")).trim().to_string();
    let scenes_path = py_str_or_empty(task.get("scenes_path"));
    let srt_path = py_str_or_empty(task.get("srt_path"));
    let has_scenes = !scenes_path.is_empty() && Path::new(&scenes_path).is_file();
    let has_srt = !srt_path.is_empty() && Path::new(&srt_path).is_file();
    if !topic.is_empty() && !has_scenes && !has_srt {
        phases.push("research".to_string());
    }
    if has_srt {
        phases.push("parse".to_string());
    }
    phases.push("storyboard".to_string());
    if is_truthy(task.get("narration")) {
        phases.push("narrate".to_string());
    }
    phases.push("compose".to_string());
    phases.push("render".to_string());
    phases.push("concat".to_string());
    if is_truthy(task.get("burn_in")) {
        phases.push("burn_in".to_string());
    }
    if is_truthy(task.get("narration"))
        || is_truthy(task.get("audio_plan"))
        || is_truthy(task.get("audio_plan_path"))
    {
        phases.push("mux".to_string());
    }
    phases
}

/// The film's product-quality verdict: `{"degraded": bool, "reason": str}`.
pub fn quality_verdict(
    degraded_narration: bool,
    scene_gate_issues: &Map<String, Value>,
    authoring: bool,
    authored: usize,
    total: usize,
    scene_records: &[Value],
) -> Value {
    let mut reasons: Vec<String> = Vec::new();
    if degraded_narration {
        reasons.push(
            "narration requested but no TTS slot was available — shipped \
             the silent video with burned-in subtitles; scene durations \
             are char-estimated, not measured from audio"
                .to_string(),
        );
    }
    if !scene_gate_issues.is_empty() {
        let first_vals: Vec<String> = scene_gate_issues
            .values()
            .next()
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .take(2)
                    .map(|item| py_str_or_empty(Some(item)))
                    .collect()
            })
            .unwrap_or_default();
        let mut keys: Vec<&str> = scene_gate_issues.keys().map(|s| s.as_str()).collect();
        keys.sort();
        reasons.push(format!(
            "{} of {} scene(s) failed the renderer quality gates ({}): {}",
            scene_gate_issues.len(),
            total,
            keys.join(", "),
            first_vals.join("; ")
        ));
    }
    let all_fell_back = authoring && total > 0 && authored == 0;
    if all_fell_back {
        reasons.push(format!(
            "boutique quality was requested but all {total} scene(s) fell \
             back to the plain template card — the film shipped, but not \
             at the quality asked for"
        ));
    }
    let mut bare: Vec<String> = Vec::new();
    for rec in scene_records {
        let mode = rec.get("mode").and_then(|v| v.as_str()).unwrap_or("");
        let exempt = is_truthy(rec.get("text_only_exempt"));
        let graphics = rec.get("graphics").and_then(|v| v.as_i64()).unwrap_or(0);
        if mode == "authored" && !exempt && graphics == 0 {
            let sid = py_str_or_empty(rec.get("scene_id"));
            bare.push(if sid.is_empty() { "?".to_string() } else { sid });
        }
    }
    if !bare.is_empty() {
        let mut sorted_bare = bare.clone();
        sorted_bare.sort();
        reasons.push(format!(
            "{} authored scene(s) shipped with NO real graphic — no \
             image/video asset and no inline SVG that draws anything \
             ({}). Imagery is available and was not \
             used; a text-only beat must declare a text_only_reason",
            bare.len(),
            sorted_bare.join(", ")
        ));
    }
    let degraded =
        degraded_narration || !scene_gate_issues.is_empty() || all_fell_back || !bare.is_empty();
    json!({
        "degraded": degraded,
        "reason": reasons.join(" | "),
    })
}

/// Verify a persisted narration manifest against scenes, request contract, and bounded WAV SHA-256s.
#[allow(clippy::too_many_arguments)]
pub fn verify_reusable_manifest(
    audio_dir: &str,
    manifest: &Value,
    scenes: &[Value],
    voice: Option<&Value>,
    speed: Option<&Value>,
    alignment: &str,
    tail_pad: Option<f64>,
) -> Option<Value> {
    let mut m_obj = manifest.as_object()?.clone();
    if !is_truthy(m_obj.get("ok")) {
        return None;
    }
    if m_obj.get("manifest_version").and_then(|v| v.as_i64()) != Some(NARRATION_MANIFEST_VERSION) {
        return None;
    }
    let resolved_tail_pad = tail_pad.unwrap_or(DEFAULT_TAIL_PAD);
    let voice_val = voice.cloned().unwrap_or(Value::Null);
    let speed_val = speed.cloned().unwrap_or(Value::Null);
    let tail_val = json!(resolved_tail_pad);
    let expected_request =
        manifest_request_contract(&voice_val, &speed_val, alignment, &tail_val).ok()?;
    if m_obj.get("request") != Some(&expected_request) {
        return None;
    }
    if scenes.iter().any(|s| !s.is_object()) {
        return None;
    }
    let expected_scenes: Vec<&Value> = scenes
        .iter()
        .filter(|s| s.get("spoken") != Some(&Value::Bool(false)))
        .collect();
    let entries_val = m_obj.get_mut("scenes")?;
    let entries = entries_val.as_array_mut()?;
    if entries.len() != expected_scenes.len() {
        return None;
    }
    let expected_ids: Vec<String> = expected_scenes
        .iter()
        .map(|s| py_str_or_empty(s.get("id")))
        .collect();
    let mut manifest_ids: Vec<String> = Vec::with_capacity(entries.len());
    let mut uniq_ids: HashSet<String> = HashSet::new();
    for e in entries.iter() {
        if !e.is_object() {
            return None;
        }
        let sid = py_str_or_empty(e.get("scene_id"));
        uniq_ids.insert(sid.clone());
        manifest_ids.push(sid);
    }
    if manifest_ids != expected_ids || uniq_ids.len() != manifest_ids.len() {
        return None;
    }

    let audio_root = std::fs::canonicalize(audio_dir).ok()?;
    let mut retained_bytes: u64 = 0;
    for (scene, entry) in expected_scenes.iter().zip(entries.iter_mut()) {
        let expected_text_hash = scene_text_sha256(&py_str_or_empty(scene.get("text")));
        if entry.get("text_sha256").and_then(|v| v.as_str()) != Some(expected_text_hash.as_str()) {
            return None;
        }
        let sc_end = as_finite_f64(scene.get("end")).unwrap_or(0.0);
        let sc_start = as_finite_f64(scene.get("start")).unwrap_or(0.0);
        let scene_duration = sc_end - sc_start;
        let source_duration = as_finite_f64(entry.get("srt_duration"))?;
        let target_duration = as_finite_f64(entry.get("target_duration"))?;
        if !scene_duration.is_finite()
            || !source_duration.is_finite()
            || !target_duration.is_finite()
        {
            return None;
        }
        if (scene_duration - source_duration).abs() > 0.002
            && (scene_duration - target_duration).abs() > 0.002
        {
            return None;
        }
        let wav_value = py_str_or_empty(entry.get("wav"));
        if wav_value.is_empty() {
            if target_duration <= 0.0 && py_str_or_empty(scene.get("text")).trim().is_empty() {
                continue;
            }
            return None;
        }
        let wav_raw_path = if Path::new(&wav_value).is_absolute() {
            Path::new(&wav_value).to_path_buf()
        } else {
            Path::new(audio_dir).join(&wav_value)
        };
        let wav_path = std::fs::canonicalize(&wav_raw_path).ok()?;
        if !wav_path.starts_with(&audio_root) {
            return None;
        }
        let declared_bytes_i64 = entry.get("wav_bytes").and_then(|v| v.as_i64())?;
        if declared_bytes_i64 <= 0 || declared_bytes_i64 as u64 > MAX_SCENE_AUDIO_BYTES as u64 {
            return None;
        }
        let declared_bytes = declared_bytes_i64 as u64;
        let meta = std::fs::metadata(&wav_path).ok()?;
        if !meta.is_file() || meta.len() != declared_bytes {
            return None;
        }
        retained_bytes = retained_bytes.saturating_add(declared_bytes);
        if retained_bytes > MAX_NARRATION_DISK_BYTES as u64 {
            return None;
        }
        let mut f = File::open(&wav_path).ok()?;
        let mut hasher = Sha256::new();
        let mut read_bytes: u64 = 0;
        let mut buf = vec![0_u8; 64 * 1024];
        loop {
            let max_to_read = ((declared_bytes - read_bytes) + 1).min(buf.len() as u64) as usize;
            let n = f.read(&mut buf[..max_to_read]).ok()?;
            if n == 0 {
                break;
            }
            read_bytes += n as u64;
            if read_bytes > declared_bytes {
                return None;
            }
            hasher.update(&buf[..n]);
        }
        let digest = hex::encode(hasher.finalize());
        if read_bytes != declared_bytes || digest != py_str_or_empty(entry.get("wav_sha256")) {
            return None;
        }
        if let Some(eobj) = entry.as_object_mut() {
            eobj.insert(
                "wav".to_string(),
                Value::String(wav_path.to_string_lossy().to_string()),
            );
        }
    }
    Some(Value::Object(m_obj))
}

/// Local media references in a composition HTML (remote/data:/escaping excluded).
pub fn scene_media_refs(html: &str) -> Vec<String> {
    let mut refs: Vec<String> = Vec::new();
    for caps in SCENE_MEDIA_SRC_RE.captures_iter(html) {
        let Some(m) = caps.get(1) else {
            continue;
        };
        let r = m.as_str().trim();
        if REMOTE_PREFIX_RE.is_match(r) {
            continue;
        }
        if Path::new(r).is_absolute() || r.split('/').any(|seg| seg == "..") {
            continue;
        }
        if !refs.iter().any(|existing| existing == r) {
            refs.push(r.to_string());
        }
    }
    refs
}

/// Build the sidecar SRT text from a scenes array.
pub fn build_sidecar_srt(scenes: &[Value]) -> String {
    if scenes.is_empty() {
        return String::new();
    }
    let mut cursor = as_finite_f64(scenes[0].get("start")).unwrap_or(0.0);
    let mut lines: Vec<String> = Vec::new();
    for (idx, sc) in scenes.iter().enumerate() {
        let content_dur = as_finite_f64(sc.get("_content_duration"))
            .filter(|&x| x != 0.0)
            .or_else(|| as_finite_f64(sc.get("content_duration_s")).filter(|&x| x != 0.0))
            .unwrap_or_else(|| {
                let end = as_finite_f64(sc.get("end")).unwrap_or(0.0);
                let start = as_finite_f64(sc.get("start")).unwrap_or(0.0);
                end - start
            });
        lines.push((idx + 1).to_string());
        lines.push(format!(
            "{} --> {}",
            format_timestamp(cursor),
            format_timestamp(cursor + content_dur)
        ));
        lines.push(py_str_or_empty(sc.get("text")));
        lines.push(String::new());
        cursor += content_dur;
    }
    lines.join("\n")
}

/// Build the prompt for revising a storyboard with user feedback.
pub fn build_revise_storyboard_prompt(scenes: &[Value], topic: &str, feedback: &str) -> String {
    let compact_scenes: Vec<Value> = scenes
        .iter()
        .map(|sc| {
            let visual = sc
                .get("visual")
                .filter(|v| is_truthy(Some(v)))
                .cloned()
                .unwrap_or_else(|| Value::String(String::new()));
            json!({
                "id": sc.get("id").cloned().unwrap_or(Value::Null),
                "start": sc.get("start").cloned().unwrap_or(Value::Null),
                "end": sc.get("end").cloned().unwrap_or(Value::Null),
                "text": sc.get("text").cloned().unwrap_or(Value::Null),
                "visual": visual,
            })
        })
        .collect();
    let current = serde_json::to_string(&compact_scenes).unwrap_or_else(|_| "[]".to_string());
    let topic_line = if topic.is_empty() {
        String::new()
    } else {
        format!("视频主题:{topic}\n")
    };
    let clipped_feedback: String = feedback.chars().take(1200).collect();
    format!(
        "这是视频分镜故事板的当前 JSON（口播时长不可变,各镜头 start/end \
必须保持连续且总时长不变）:\n```json\n{current}\n```\n\n\
{topic_line}\
用户的修改意见:\n{clipped_feedback}\n\n\
请按意见修改故事板,输出同样的 JSON 数组(每镜头 id/start/end/text/\
visual),只输出 JSON。"
    )
}

/// Parse and validate a revised storyboard reply against storyboard & shot-contract gates.
pub fn parse_revised_storyboard(
    content: &str,
    span_start: f64,
    span_end: f64,
) -> Result<Vec<Value>, RpcError> {
    let Some(m) = JSON_ARRAY_RE.find(content) else {
        return Err(RpcError::value_error("revision reply has no JSON array"));
    };
    let parsed: Value = serde_json::from_str(m.as_str())
        .map_err(|e| RpcError::value_error(format!("invalid JSON in revision reply: {e}")))?;
    let Some(revised) = parsed.as_array() else {
        return Err(RpcError::value_error("revision is not a scenes array"));
    };
    if revised.len() < 2 {
        return Err(RpcError::value_error("revision is not a scenes array"));
    }
    let errors = check_storyboard(&parsed, [span_start, span_end], 0.05);
    if !errors.is_empty() {
        let joined = errors
            .iter()
            .take(3)
            .cloned()
            .collect::<Vec<_>>()
            .join(" | ");
        return Err(RpcError::value_error(format!(
            "revised storyboard fails its gate: {joined}"
        )));
    }
    let normalised = normalise_film_plan(revised);
    let norm_val = Value::Array(normalised.clone());
    let shot_errors = shot_contract_errors(&norm_val);
    if !shot_errors.is_empty() {
        let joined = shot_errors
            .iter()
            .take(3)
            .cloned()
            .collect::<Vec<_>>()
            .join(" | ");
        return Err(RpcError::value_error(format!(
            "revised shot plan failed its contract: {joined}"
        )));
    }
    Ok(normalised)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scene_media_refs_build_sidecar_srt_and_parse_revised_storyboard_enforce_gates() {
        let html = r#"
            <img src="assets/a.png"/>
            <img src="assets/a.png"/>
            <img src="https://example.com/remote.png"/>
            <img src="../secret.png"/>
            <img src="/abs/file.png"/>
            <video src="assets/clip.mp4"></video>
        "#;
        assert_eq!(
            scene_media_refs(html),
            vec!["assets/a.png", "assets/clip.mp4"]
        );

        let scenes = vec![
            json!({"id": "s1", "start": 0.0, "end": 3.0, "text": "Opening beat"}),
            json!({"id": "s2", "start": 3.0, "end": 7.5, "text": "Closing beat"}),
        ];
        let srt = build_sidecar_srt(&scenes);
        assert!(
            srt.contains("00:00:00,000 --> 00:00:03,000\nOpening beat"),
            "{srt}"
        );
        assert!(
            srt.contains("00:00:03,000 --> 00:00:07,500\nClosing beat"),
            "{srt}"
        );

        let reply = format!(
            "Here is the revision:\n```json\n{}\n```",
            serde_json::to_string(&scenes).unwrap()
        );
        let revised = parse_revised_storyboard(&reply, 0.0, 7.5).expect("valid revision");
        assert_eq!(revised.len(), 2);
        assert_eq!(revised[0]["narrative_role"], json!("hook"));

        let no_arr = parse_revised_storyboard("no array", 0.0, 7.5).unwrap_err();
        assert_eq!(no_arr.error_type, "ValueError");
        assert_eq!(no_arr.message, "revision reply has no JSON array");

        let gap_reply = r#"[{"id":"s1","start":0.0,"end":2.0,"text":"a"},{"id":"s2","start":4.0,"end":7.5,"text":"b"}]"#;
        let gap_err = parse_revised_storyboard(gap_reply, 0.0, 7.5).unwrap_err();
        assert_eq!(gap_err.error_type, "ValueError");
        assert!(
            gap_err
                .message
                .contains("revised storyboard fails its gate"),
            "{}",
            gap_err.message
        );
    }
}
