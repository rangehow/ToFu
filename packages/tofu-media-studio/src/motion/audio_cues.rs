use crate::common::{py_round, py_round_i64, py_str, py_str_or_empty, RpcError};
use crate::slides::pptd::{py_repr_str, realpath_like};
use regex::Regex;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::Path;
use std::sync::OnceLock;
use url::Url;

pub const AUDIO_CONTRACT_VERSION: &str = "motion-audio-v1";
const MAX_CUES: usize = 128;

const SAFE_LOCAL_LICENSES: &[&str] = &["original", "user-provided", "internal"];
const CUE_KINDS: &[&str] = &[
    "whoosh",
    "impact",
    "riser",
    "sparkle",
    "transition",
    "foley",
    "ambience",
    "click",
    "typing",
    "custom",
];

fn safe_name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[^A-Za-z0-9._-]+").expect("valid regex"))
}

fn cue_id_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z0-9_-]{1,64}$").expect("valid regex"))
}

fn clamped_number(v: Option<&Value>, fallback: f64, low: f64, high: f64) -> f64 {
    let parsed = match v {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok(),
        Some(Value::Bool(true)) => Some(1.0),
        Some(Value::Bool(false)) => Some(0.0),
        _ => None,
    };
    let val = parsed.filter(|x| !x.is_nan()).unwrap_or(fallback);
    val.clamp(low, high)
}

fn safe_name(path: &str) -> String {
    let base = Path::new(path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    let cleaned = safe_name_re().replace_all(base, "-");
    let trimmed = cleaned.trim_matches('-');
    if trimmed.is_empty() {
        "audio.bin".to_string()
    } else {
        trimmed.to_string()
    }
}

pub fn sha256_file(path: &Path) -> Result<String, std::io::Error> {
    let mut f = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

fn asset_metadata(raw: &Value, label: &str) -> Result<serde_json::Map<String, Value>, RpcError> {
    let license_name = py_str_or_empty(raw.get("license")).trim().to_string();
    let source_url = py_str_or_empty(raw.get("source_url")).trim().to_string();
    let attribution = py_str_or_empty(raw.get("attribution")).trim().to_string();
    if license_name.is_empty() {
        return Err(RpcError::value_error(format!(
            "{label}: license is required"
        )));
    }
    let low_lic = license_name.to_ascii_lowercase();
    let local_license = SAFE_LOCAL_LICENSES.contains(&low_lic.as_str());
    if !local_license {
        let url_ok = Url::parse(&source_url).is_ok_and(|u| {
            matches!(u.scheme(), "http" | "https") && u.host_str().is_some_and(|h| !h.is_empty())
        });
        if !url_ok {
            return Err(RpcError::value_error(format!(
                "{label}: non-original audio requires source_url"
            )));
        }
    }
    if low_lic.contains("cc-by") && attribution.is_empty() {
        return Err(RpcError::value_error(format!(
            "{label}: CC-BY audio requires attribution text"
        )));
    }
    let mut meta = serde_json::Map::new();
    meta.insert(
        "title".to_string(),
        json!(py_str_or_empty(raw.get("title")).trim()),
    );
    meta.insert("license".to_string(), json!(license_name));
    meta.insert("source_url".to_string(), json!(source_url));
    meta.insert("attribution".to_string(), json!(attribution));
    Ok(meta)
}

fn resolve_local_asset(path_val: Option<&Value>, base_dir: &str) -> Result<String, RpcError> {
    let raw = py_str_or_empty(path_val).trim().to_string();
    if raw.is_empty() {
        return Err(RpcError::value_error("audio asset path is required"));
    }
    if let Ok(u) = Url::parse(&raw) {
        if matches!(u.scheme(), "http" | "https") {
            return Err(RpcError::value_error(
                "audio assets must be local; runtime downloads are forbidden",
            ));
        }
    }
    let raw_path = Path::new(&raw);
    let candidate = if raw_path.is_absolute() {
        raw_path.to_path_buf()
    } else {
        Path::new(base_dir).join(raw_path)
    };
    let resolved = realpath_like(&candidate);
    let root = realpath_like(Path::new(base_dir));
    if !resolved.starts_with(&root) {
        return Err(RpcError::value_error(format!(
            "audio asset escapes its plan directory: {}",
            py_repr_str(&raw)
        )));
    }
    if !resolved.is_file() {
        return Err(RpcError::value_error(format!(
            "audio asset does not exist: {}",
            py_repr_str(&raw)
        )));
    }
    Ok(resolved.to_string_lossy().into_owned())
}

fn stage_asset(
    path: &str,
    stage_dir: &str,
    staged: &mut HashMap<String, serde_json::Map<String, Value>>,
) -> Result<serde_json::Map<String, Value>, RpcError> {
    let sha = sha256_file(Path::new(path))
        .map_err(|e| RpcError::value_error(format!("cannot hash audio asset {path}: {e}")))?;
    if let Some(existing) = staged.get(&sha) {
        return Ok(existing.clone());
    }
    std::fs::create_dir_all(stage_dir)
        .map_err(|e| RpcError::value_error(format!("cannot create stage dir: {e}")))?;
    let dest = Path::new(stage_dir).join(format!("{}-{}", &sha[..12], safe_name(path)));
    if !dest.is_file() {
        let tmp = Path::new(stage_dir).join(format!(
            ".{}-{}.{}.tmp",
            &sha[..12],
            safe_name(path),
            std::process::id()
        ));
        std::fs::copy(path, &tmp)
            .map_err(|e| RpcError::value_error(format!("cannot stage audio asset: {e}")))?;
        std::fs::rename(&tmp, &dest)
            .map_err(|e| RpcError::value_error(format!("cannot commit staged audio asset: {e}")))?;
    }
    let bytes = std::fs::metadata(&dest).map(|m| m.len()).unwrap_or(0);
    let mut rec = serde_json::Map::new();
    rec.insert(
        "asset_path".to_string(),
        json!(dest.to_string_lossy().into_owned()),
    );
    rec.insert("sha256".to_string(), json!(sha));
    rec.insert("bytes".to_string(), json!(bytes));
    staged.insert(sha, rec.clone());
    Ok(rec)
}

pub fn beat_grid(raw: Option<&Value>) -> Result<Value, RpcError> {
    let Some(val) = raw else {
        return Ok(json!({}));
    };
    match val {
        Value::Null => return Ok(json!({})),
        Value::Object(m) if m.is_empty() => return Ok(json!({})),
        Value::Bool(false) => return Ok(json!({})),
        Value::Object(_) => {}
        _ => return Err(RpcError::value_error("beat_grid must be an object")),
    }
    let bpm = clamped_number(val.get("bpm"), 0.0, 0.0, 400.0);
    if !(20.0..=300.0).contains(&bpm) {
        return Err(RpcError::value_error(
            "beat_grid bpm must be between 20 and 300",
        ));
    }
    let verified = val
        .get("verified")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let offset = clamped_number(val.get("offset_s"), 0.0, -30.0, 30.0);
    let observations_val = val.get("beat_observations_s").filter(|v| !v.is_null());
    let observations = match observations_val {
        None => None,
        Some(Value::Array(a)) => Some(a),
        Some(_) => {
            return Err(RpcError::value_error(
                "beat_observations_s must be a list of seconds/nulls",
            ))
        }
    };
    if verified && observations.is_none_or(|o| o.len() < 4) {
        return Err(RpcError::value_error(
            "verified beat_grid requires at least 4 beat observations",
        ));
    }

    let mut residuals: Vec<(usize, f64)> = Vec::new();
    let mut clean_observations: Vec<Value> = Vec::new();
    if let Some(obs) = observations {
        let period = 60.0 / bpm;
        for (index, item) in obs.iter().enumerate() {
            if item.is_null() {
                clean_observations.push(Value::Null);
                continue;
            }
            let observed = match item {
                Value::Number(n) => n.as_f64(),
                Value::String(s) => s.trim().parse::<f64>().ok(),
                Value::Bool(true) => Some(1.0),
                Value::Bool(false) => Some(0.0),
                _ => None,
            }
            .ok_or_else(|| {
                RpcError::value_error(format!("beat observation #{index} is not a second/null"))
            })?;
            if !observed.is_finite() || observed < 0.0 {
                return Err(RpcError::value_error(format!(
                    "beat observation #{index} must be a finite second"
                )));
            }
            clean_observations.push(json!(py_round(observed, 6)));
            residuals.push((index, observed - (offset + (index as f64) * period)));
        }
    }

    let (residual, match_ratio, mean_abs_ms, drift_ms) = if !residuals.is_empty() {
        let res_max = residuals
            .iter()
            .map(|(_, v)| v.abs())
            .fold(0.0f64, f64::max)
            * 1000.0;
        let mr = (residuals.len() as f64) / (clean_observations.len() as f64);
        let mean_abs =
            residuals.iter().map(|(_, v)| v.abs()).sum::<f64>() / (residuals.len() as f64) * 1000.0;
        let drift = if residuals.len() > 1 {
            let n = residuals.len() as f64;
            let mean_i = residuals.iter().map(|(i, _)| *i as f64).sum::<f64>() / n;
            let mean_r = residuals.iter().map(|(_, v)| *v).sum::<f64>() / n;
            let denom: f64 = residuals
                .iter()
                .map(|(i, _)| ((*i as f64) - mean_i).powi(2))
                .sum();
            let slope = if denom != 0.0 {
                residuals
                    .iter()
                    .map(|(i, v)| ((*i as f64) - mean_i) * (*v - mean_r))
                    .sum::<f64>()
                    / denom
            } else {
                0.0
            };
            slope.abs() * (clean_observations.len().saturating_sub(1) as f64) * 1000.0
        } else {
            0.0
        };
        (res_max, mr, mean_abs, drift)
    } else {
        (
            clamped_number(val.get("max_residual_ms"), 9999.0, 0.0, 9999.0),
            clamped_number(val.get("match_ratio"), 0.0, 0.0, 1.0),
            clamped_number(val.get("mean_abs_ms"), 9999.0, 0.0, 9999.0),
            clamped_number(val.get("drift_ms"), 9999.0, 0.0, 9999.0),
        )
    };

    let claimed_first_valid = val
        .get("first_beat_valid")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let first_observed = !clean_observations.is_empty()
        && !clean_observations[0].is_null()
        && !residuals.is_empty()
        && residuals[0].0 == 0
        && residuals[0].1.abs() <= 0.015;
    let first_beat_valid = claimed_first_valid && first_observed;
    if verified
        && !(residual <= 15.0
            && match_ratio >= 0.98
            && mean_abs_ms < 10.0
            && drift_ms < 5.0
            && first_beat_valid)
    {
        return Err(RpcError::value_error(
            "verified beat_grid requires residual<=15ms, match>=98%, mean_abs<10ms, drift<5ms and a valid first beat",
        ));
    }
    let analysis_source = {
        let s = py_str_or_empty(val.get("analysis_source"));
        if s.is_empty() {
            "manual".to_string()
        } else {
            s
        }
    };
    Ok(json!({
        "bpm": py_round(bpm, 5),
        "offset_s": py_round(offset, 6),
        "beat_observations_s": clean_observations,
        "max_residual_ms": py_round(residual, 3),
        "match_ratio": py_round(match_ratio, 5),
        "mean_abs_ms": py_round(mean_abs_ms, 3),
        "drift_ms": py_round(drift_ms, 3),
        "first_beat_valid": first_beat_valid,
        "verified": verified,
        "analysis_source": analysis_source,
    }))
}

fn cue_target(
    raw: &Value,
    scenes_by_id: &HashMap<String, &Value>,
    beat: &Value,
    duration: f64,
    label: &str,
) -> Result<f64, RpcError> {
    let target = if let Some(b_val) = raw.get("beat").filter(|v| !v.is_null()) {
        if !beat.as_object().is_some_and(|m| !m.is_empty()) {
            return Err(RpcError::value_error(format!(
                "{label}: beat target requires beat_grid"
            )));
        }
        if !beat
            .get("verified")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            return Err(RpcError::value_error(format!(
                "{label}: beat target requires a verified beat_grid"
            )));
        }
        let b_num = b_val
            .as_f64()
            .ok_or_else(|| RpcError::value_error(format!("{label}: invalid beat number")))?;
        beat["offset_s"].as_f64().unwrap_or(0.0)
            + b_num * 60.0 / beat["bpm"].as_f64().unwrap_or(120.0)
    } else if let Some(at_val) = raw.get("at_s").filter(|v| !v.is_null()) {
        at_val
            .as_f64()
            .ok_or_else(|| RpcError::value_error(format!("{label}: invalid at_s")))?
    } else {
        let sid = py_str_or_empty(raw.get("scene_id"));
        let Some(scene) = scenes_by_id.get(&sid) else {
            return Err(RpcError::value_error(format!(
                "{label}: unknown scene_id {}",
                py_repr_str(&sid)
            )));
        };
        let start = scene
            .get("timeline_start_s")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let content = scene
            .get("content_duration_s")
            .and_then(Value::as_f64)
            .filter(|&v| v != 0.0)
            .unwrap_or_else(|| {
                scene.get("end").and_then(Value::as_f64).unwrap_or(0.0)
                    - scene.get("start").and_then(Value::as_f64).unwrap_or(0.0)
            });
        if raw.get("progress").is_some_and(|v| !v.is_null()) {
            let progress = clamped_number(raw.get("progress"), 0.0, 0.0, 1.0);
            start + progress * content
        } else {
            start + clamped_number(raw.get("offset_s"), 0.0, 0.0, content.max(0.0))
        }
    };
    if !(0.0 <= target && target <= duration) {
        return Err(RpcError::value_error(format!(
            "{label}: target {target:.3}s is outside the film"
        )));
    }
    Ok(target)
}

pub fn beat_alignment(beat: &Value, scenes: &[Value], mode: &str, fps: f64) -> Value {
    if mode == "off"
        || !beat.as_object().is_some_and(|m| !m.is_empty())
        || !beat
            .get("verified")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    {
        return json!({
            "checked": 0,
            "failed": 0,
            "max_error_frames": 0.0,
            "status": if mode == "off" { "off" } else { "unverified" },
        });
    }
    let period = 60.0 / beat["bpm"].as_f64().unwrap_or(120.0);
    let offset = beat["offset_s"].as_f64().unwrap_or(0.0);
    let mut items = Vec::new();
    for scene in scenes.iter().skip(1) {
        let trans_dur = scene
            .get("transition_in_duration_s")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        if trans_dur == 0.0 {
            continue;
        }
        let time_s = scene
            .get("timeline_start_s")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let beat_no = py_round_i64((time_s - offset) / period);
        let beat_time = offset + (beat_no as f64) * period;
        let error_s = (time_s - beat_time).abs();
        let error_frames = error_s * fps;
        items.push(json!({
            "scene_id": py_str_or_empty(scene.get("id")),
            "time_s": py_round(time_s, 6),
            "nearest_beat": beat_no,
            "error_ms": py_round(error_s * 1000.0, 3),
            "error_frames": py_round(error_frames, 3),
            "ok": error_frames <= 3.0,
        }));
    }
    let failed = items
        .iter()
        .filter(|i| !i.get("ok").and_then(Value::as_bool).unwrap_or(false))
        .count();
    let max_ef = items
        .iter()
        .filter_map(|i| i.get("error_frames").and_then(Value::as_f64))
        .fold(0.0f64, f64::max);
    json!({
        "checked": items.len(),
        "failed": failed,
        "max_error_frames": max_ef,
        "status": if failed == 0 { "passed" } else { "failed" },
        "items": items,
    })
}

pub fn normalise_audio_plan(
    plan: &Value,
    scenes: &[Value],
    base_dir: &str,
    stage_dir: &str,
    program_duration: f64,
) -> Result<Value, RpcError> {
    let Some(plan_obj) = plan.as_object() else {
        return Err(RpcError::value_error("audio_plan must be an object"));
    };
    let supplied_version = py_str_or_empty(plan_obj.get("version")).trim().to_string();
    if !supplied_version.is_empty() && supplied_version != AUDIO_CONTRACT_VERSION {
        return Err(RpcError::value_error(format!(
            "unsupported audio plan version {}",
            py_repr_str(&supplied_version)
        )));
    }
    let duration = program_duration.max(0.001);
    let beat = beat_grid(plan_obj.get("beat_grid"))?;
    let mut scenes_by_id: HashMap<String, &Value> = HashMap::new();
    for s in scenes {
        scenes_by_id.insert(py_str_or_empty(s.get("id")), s);
    }
    let mut staged: HashMap<String, serde_json::Map<String, Value>> = HashMap::new();
    let beat_sync_mode = {
        let s = py_str_or_empty(plan_obj.get("beat_sync_mode")).to_ascii_lowercase();
        if s.is_empty() {
            "audit".to_string()
        } else {
            s
        }
    };
    if !matches!(beat_sync_mode.as_str(), "off" | "audit" | "required") {
        return Err(RpcError::value_error(
            "beat_sync_mode must be off|audit|required",
        ));
    }

    let mix_in = plan_obj.get("mix").and_then(Value::as_object);
    let mix = json!({
        "narration_gain_db": clamped_number(mix_in.and_then(|m| m.get("narration_gain_db")), 0.0, -24.0, 12.0),
        "ducking_db": clamped_number(mix_in.and_then(|m| m.get("ducking_db")), 10.0, 0.0, 30.0),
        "loudness_lufs": clamped_number(mix_in.and_then(|m| m.get("loudness_lufs")), -14.0, -24.0, -9.0),
    });

    let mut bgm_out = json!({});
    if let Some(bgm) = plan_obj.get("bgm").filter(|v| match v {
        Value::Null => false,
        Value::Object(m) => !m.is_empty(),
        Value::Bool(false) => false,
        _ => true,
    }) {
        if !bgm.is_object() {
            return Err(RpcError::value_error("bgm must be an object"));
        }
        let source = resolve_local_asset(bgm.get("asset"), base_dir)?;
        let staged_asset = stage_asset(&source, stage_dir, &mut staged)?;
        let meta = asset_metadata(bgm, "bgm")?;
        let mut m = serde_json::Map::new();
        m.extend(staged_asset);
        m.extend(meta);
        m.insert(
            "gain_db".to_string(),
            json!(clamped_number(bgm.get("gain_db"), -12.0, -60.0, 6.0)),
        );
        m.insert(
            "trim_start_s".to_string(),
            json!(clamped_number(bgm.get("trim_start_s"), 0.0, 0.0, 86400.0)),
        );
        m.insert(
            "fade_in_s".to_string(),
            json!(clamped_number(bgm.get("fade_in_s"), 1.0, 0.0, duration)),
        );
        m.insert(
            "fade_out_s".to_string(),
            json!(clamped_number(bgm.get("fade_out_s"), 1.5, 0.0, duration)),
        );
        m.insert(
            "loop".to_string(),
            json!(bgm.get("loop").and_then(Value::as_bool).unwrap_or(true)),
        );
        bgm_out = Value::Object(m);
    }

    let cues_raw = match plan_obj.get("cues") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(a)) => a.clone(),
        Some(_) => return Err(RpcError::value_error("audio cues must be a list")),
    };
    if cues_raw.len() > MAX_CUES {
        return Err(RpcError::value_error(format!(
            "audio cues exceed the {MAX_CUES}-cue limit"
        )));
    }
    let mut seen_ids: HashSet<String> = HashSet::new();
    let mut cues_out: Vec<Value> = Vec::with_capacity(cues_raw.len());
    for (idx_zero, cue) in cues_raw.iter().enumerate() {
        let index = idx_zero + 1;
        if !cue.is_object() {
            return Err(RpcError::value_error(format!(
                "audio cue #{index} must be an object"
            )));
        }
        let cid_raw = py_str_or_empty(cue.get("id")).trim().to_string();
        let cue_id = if cid_raw.is_empty() {
            format!("cue-{index:03}")
        } else {
            cid_raw
        };
        if !cue_id_re().is_match(&cue_id) {
            return Err(RpcError::value_error(format!(
                "audio cue #{index} has invalid id"
            )));
        }
        if !seen_ids.insert(cue_id.clone()) {
            return Err(RpcError::value_error(format!(
                "duplicate audio cue id {}",
                py_repr_str(&cue_id)
            )));
        }
        let kind_raw = py_str_or_empty(cue.get("kind")).trim().to_ascii_lowercase();
        let kind = if kind_raw.is_empty() {
            "custom".to_string()
        } else {
            kind_raw
        };
        if !CUE_KINDS.contains(&kind.as_str()) {
            return Err(RpcError::value_error(format!(
                "audio cue {cue_id}: unsupported kind {}",
                py_repr_str(&kind)
            )));
        }
        let source = resolve_local_asset(cue.get("asset"), base_dir)?;
        let staged_asset = stage_asset(&source, stage_dir, &mut staged)?;
        let target = cue_target(
            cue,
            &scenes_by_id,
            &beat,
            duration,
            &format!("audio cue {cue_id}"),
        )?;
        let peak = clamped_number(cue.get("peak_offset_s"), 0.0, 0.0, 30.0);
        let unclamped_start = target - peak;
        let start = unclamped_start.max(0.0);
        let mut trim_start = clamped_number(cue.get("trim_start_s"), 0.0, 0.0, 86400.0);
        if unclamped_start < 0.0 {
            trim_start += -unclamped_start;
        }
        let max_dur = (duration - start).max(0.01);
        let cue_duration = clamped_number(cue.get("duration_s"), duration - start, 0.01, max_dur);
        let meta = asset_metadata(cue, &format!("audio cue {cue_id}"))?;
        let mut cm = serde_json::Map::new();
        cm.insert("id".to_string(), json!(cue_id));
        cm.insert("kind".to_string(), json!(kind));
        cm.extend(staged_asset);
        cm.extend(meta);
        cm.insert("target_s".to_string(), json!(py_round(target, 6)));
        cm.insert("start_s".to_string(), json!(py_round(start, 6)));
        cm.insert("peak_offset_s".to_string(), json!(py_round(peak, 6)));
        cm.insert("trim_start_s".to_string(), json!(py_round(trim_start, 6)));
        cm.insert("duration_s".to_string(), json!(py_round(cue_duration, 6)));
        cm.insert(
            "gain_db".to_string(),
            json!(clamped_number(cue.get("gain_db"), -7.0, -60.0, 18.0)),
        );
        cm.insert(
            "fade_in_s".to_string(),
            json!(clamped_number(cue.get("fade_in_s"), 0.0, 0.0, cue_duration)),
        );
        cm.insert(
            "fade_out_s".to_string(),
            json!(clamped_number(
                cue.get("fade_out_s"),
                0.0,
                0.0,
                cue_duration
            )),
        );
        cm.insert(
            "scene_id".to_string(),
            json!(py_str_or_empty(cue.get("scene_id"))),
        );
        cm.insert(
            "action".to_string(),
            json!(py_str_or_empty(cue.get("action")).trim()),
        );
        cues_out.push(Value::Object(cm));
    }

    if bgm_out.as_object().is_none_or(|m| m.is_empty()) && cues_out.is_empty() {
        return Err(RpcError::value_error(
            "audio_plan contains no BGM or SFX cues",
        ));
    }
    let alignment = beat_alignment(&beat, scenes, &beat_sync_mode, 30.0);
    if beat_sync_mode == "required" && alignment["failed"].as_u64().unwrap_or(0) > 0 {
        return Err(RpcError::value_error(
            "required beat sync failed: transition cuts exceed 3 frames",
        ));
    }
    Ok(json!({
        "version": AUDIO_CONTRACT_VERSION,
        "program_duration_s": py_round(duration, 4),
        "beat_grid": beat,
        "beat_sync_mode": beat_sync_mode,
        "beat_alignment": alignment,
        "bgm": bgm_out,
        "cues": cues_out,
        "mix": mix,
    }))
}

pub fn audio_plan_errors(plan: Option<&Value>) -> Vec<String> {
    let Some(p) = plan else {
        return Vec::new();
    };
    if p.is_null() {
        return Vec::new();
    }
    let Some(obj) = p.as_object() else {
        return vec!["audio plan is not an object".to_string()];
    };
    let mut errors = Vec::new();
    if obj.get("version").and_then(Value::as_str) != Some(AUDIO_CONTRACT_VERSION) {
        errors.push("audio plan has an unknown contract version".to_string());
    }
    let mut items: Vec<(String, &Value)> = Vec::new();
    if let Some(bgm) = obj
        .get("bgm")
        .filter(|v| v.as_object().is_some_and(|m| !m.is_empty()))
    {
        items.push(("bgm".to_string(), bgm));
    }
    if let Some(cues) = obj.get("cues").and_then(Value::as_array) {
        for cue in cues {
            if cue.as_object().is_some_and(|m| !m.is_empty()) {
                let cid = cue
                    .get("id")
                    .map(py_str)
                    .unwrap_or_else(|| "None".to_string());
                items.push((format!("cue {cid}"), cue));
            }
        }
    }
    let mut hashes: HashMap<String, String> = HashMap::new();
    for (label, item) in items {
        let path = py_str_or_empty(item.get("asset_path"));
        if path.is_empty() || !Path::new(&path).is_file() {
            errors.push(format!("{label}: staged asset is missing"));
        } else if let Some(expected_sha) = item
            .get("sha256")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            let actual = if let Some(h) = hashes.get(&path) {
                h.clone()
            } else {
                match sha256_file(Path::new(&path)) {
                    Ok(h) => {
                        hashes.insert(path.clone(), h.clone());
                        h
                    }
                    Err(e) => {
                        errors.push(format!("{label}: cannot hash staged asset: {e}"));
                        hashes.insert(path.clone(), String::new());
                        String::new()
                    }
                }
            };
            if !actual.is_empty() && actual != expected_sha {
                errors.push(format!("{label}: staged asset hash drift"));
            }
        }
        let has_sha = item
            .get("sha256")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        let has_lic = item
            .get("license")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        if !has_sha || !has_lic {
            errors.push(format!("{label}: provenance is incomplete"));
        }
    }
    errors
}

pub fn audio_plan_summary(plan: Option<&Value>) -> Value {
    let Some(obj) = plan.and_then(Value::as_object).filter(|m| !m.is_empty()) else {
        return json!({
            "enabled": false,
            "bgm": false,
            "cues": 0,
            "beat_synced": false,
        });
    };
    let mut lic_set: HashSet<String> = HashSet::new();
    if let Some(bgm) = obj.get("bgm") {
        let l = py_str_or_empty(bgm.get("license"));
        if !l.is_empty() {
            lic_set.insert(l);
        }
    }
    if let Some(cues) = obj.get("cues").and_then(Value::as_array) {
        for c in cues {
            let l = py_str_or_empty(c.get("license"));
            if !l.is_empty() {
                lic_set.insert(l);
            }
        }
    }
    let mut licenses: Vec<String> = lic_set.into_iter().collect();
    licenses.sort();
    json!({
        "enabled": true,
        "contract_version": obj.get("version").cloned().unwrap_or(Value::Null),
        "bgm": obj.get("bgm").and_then(Value::as_object).is_some_and(|m| !m.is_empty()),
        "cues": obj.get("cues").and_then(Value::as_array).map(Vec::len).unwrap_or(0),
        "beat_synced": obj.get("beat_grid").and_then(|b| b.get("verified")).and_then(Value::as_bool).unwrap_or(false),
        "beat_alignment": obj.get("beat_alignment").and_then(Value::as_object).cloned().map(Value::Object).unwrap_or_else(|| json!({})),
        "licenses": licenses,
    })
}

pub fn audio_plan_template() -> Value {
    json!({
        "version": AUDIO_CONTRACT_VERSION,
        "beat_grid": {
            "bpm": 128.0,
            "offset_s": 0.2244,
            "beat_observations_s": [],
            "verified": false,
            "max_residual_ms": 0,
            "match_ratio": 0,
            "mean_abs_ms": 0,
            "drift_ms": 0,
            "first_beat_valid": false,
            "analysis_source": "manual-or-librosa-grid-fit",
        },
        "beat_sync_mode": "audit",
        "bgm": {
            "asset": "audio/bgm.mp3",
            "title": "Track title",
            "license": "user-provided",
            "source_url": "",
            "attribution": "",
            "gain_db": -12,
            "fade_in_s": 1.0,
            "fade_out_s": 1.5,
            "loop": true,
        },
        "cues": [{
            "id": "hero-impact",
            "kind": "impact",
            "asset": "audio/impact.wav",
            "license": "user-provided",
            "scene_id": "scene-001",
            "progress": 0.5,
            "peak_offset_s": 0.08,
            "duration_s": 1.2,
            "gain_db": -6,
            "action": "hero subject lands",
        }],
        "mix": {
            "narration_gain_db": 0,
            "ducking_db": 10,
            "loudness_lufs": -14,
        },
    })
}

pub fn format_audio_attribution(plan: &Value) -> String {
    let mut lines = vec![
        format!("Audio attribution — {AUDIO_CONTRACT_VERSION}"),
        "Assets are content-addressed in audio_plan.json.".to_string(),
        String::new(),
    ];
    let mut seen: HashSet<String> = HashSet::new();
    let mut items: Vec<(&str, &Value)> = Vec::new();
    if let Some(bgm) = plan
        .get("bgm")
        .filter(|v| v.as_object().is_some_and(|m| !m.is_empty()))
    {
        items.push(("BGM", bgm));
    }
    if let Some(cues) = plan.get("cues").and_then(Value::as_array) {
        for cue in cues {
            if cue.as_object().is_some_and(|m| !m.is_empty()) {
                items.push(("SFX", cue));
            }
        }
    }
    for (kind, item) in items {
        let sha = py_str_or_empty(item.get("sha256"));
        if !seen.insert(sha.clone()) {
            continue;
        }
        let title_raw = py_str_or_empty(item.get("title"));
        let title = if title_raw.is_empty() {
            let ap = py_str_or_empty(item.get("asset_path"));
            Path::new(&ap)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_string()
        } else {
            title_raw
        };
        let lic = {
            let l = py_str_or_empty(item.get("license"));
            if l.is_empty() {
                "unknown".to_string()
            } else {
                l
            }
        };
        lines.push(format!("- {kind}: {title}"));
        lines.push(format!("  License: {lic}"));
        let src = py_str_or_empty(item.get("source_url"));
        if !src.is_empty() {
            lines.push(format!("  Source: {src}"));
        }
        let attr = py_str_or_empty(item.get("attribution"));
        if !attr.is_empty() {
            lines.push(format!("  Attribution: {attr}"));
        }
        lines.push(format!(
            "  SHA-256: {}",
            if sha.is_empty() { "unknown" } else { &sha }
        ));
    }
    format!("{}\n", lines.join("\n"))
}

pub fn mix_args(
    ffmpeg: &str,
    video_path: &str,
    narration_path: &str,
    plan: &Value,
    output: &str,
) -> Result<(Vec<String>, String), RpcError> {
    let duration = plan
        .get("program_duration_s")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let mut args = vec![
        ffmpeg.to_string(),
        "-y".to_string(),
        "-i".to_string(),
        video_path.to_string(),
    ];
    let mut input_index = 1usize;
    let mut narration_index = None;
    if !narration_path.is_empty() {
        narration_index = Some(input_index);
        args.push("-i".to_string());
        args.push(narration_path.to_string());
        input_index += 1;
    }
    let bgm = plan
        .get("bgm")
        .filter(|v| v.as_object().is_some_and(|m| !m.is_empty()));
    let mut bgm_index = None;
    if let Some(b) = bgm {
        bgm_index = Some(input_index);
        if b.get("loop").and_then(Value::as_bool).unwrap_or(false) {
            args.push("-stream_loop".to_string());
            args.push("-1".to_string());
        }
        args.push("-i".to_string());
        args.push(py_str_or_empty(b.get("asset_path")));
        input_index += 1;
    }
    let empty_vec = Vec::new();
    let cues = plan
        .get("cues")
        .and_then(Value::as_array)
        .unwrap_or(&empty_vec);
    let mut cue_indexes = Vec::with_capacity(cues.len());
    for cue in cues {
        cue_indexes.push(input_index);
        args.push("-i".to_string());
        args.push(py_str_or_empty(cue.get("asset_path")));
        input_index += 1;
    }

    let mut filters: Vec<String> = Vec::new();
    let mut mix_labels: Vec<String> = Vec::new();
    let mut voice_side = String::new();

    if let Some(ni) = narration_index {
        let gain = plan
            .get("mix")
            .and_then(|m| m.get("narration_gain_db"))
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        filters.push(format!(
            "[{ni}:a]aresample=48000,apad,atrim=duration={duration:.4},volume={gain:.2}dB[voice0]"
        ));
        if bgm.is_some() {
            filters.push("[voice0]asplit=2[voice][voice_sc]".to_string());
            mix_labels.push("[voice]".to_string());
            voice_side = "[voice_sc]".to_string();
        } else {
            mix_labels.push("[voice0]".to_string());
        }
    }

    if let (Some(bi), Some(b)) = (bgm_index, bgm) {
        let trim = b.get("trim_start_s").and_then(Value::as_f64).unwrap_or(0.0);
        let gain = b
            .get("gain_db")
            .and_then(Value::as_f64)
            .filter(|&v| v != 0.0)
            .unwrap_or(-12.0);
        let fade_in = b.get("fade_in_s").and_then(Value::as_f64).unwrap_or(0.0);
        let fade_out = b.get("fade_out_s").and_then(Value::as_f64).unwrap_or(0.0);
        let mut chain = format!(
            "[{bi}:a]aresample=48000,atrim=start={trim:.4}:duration={duration:.4},asetpts=PTS-STARTPTS,volume={gain:.2}dB"
        );
        if fade_in != 0.0 {
            chain.push_str(&format!(",afade=t=in:st=0:d={fade_in:.4}"));
        }
        if fade_out != 0.0 {
            chain.push_str(&format!(
                ",afade=t=out:st={:.4}:d={fade_out:.4}",
                (duration - fade_out).max(0.0)
            ));
        }
        chain.push_str("[bgm0]");
        filters.push(chain);
        if !voice_side.is_empty() {
            let duck = plan
                .get("mix")
                .and_then(|m| m.get("ducking_db"))
                .and_then(Value::as_f64)
                .filter(|&v| v != 0.0)
                .unwrap_or(10.0);
            let ratio = (1.0 + duck / 2.0).clamp(2.0, 20.0);
            filters.push(format!(
                "[bgm0]{voice_side}sidechaincompress=threshold=0.06:ratio={ratio:.2}:attack=20:release=450[bgm]"
            ));
            mix_labels.push("[bgm]".to_string());
        } else {
            mix_labels.push("[bgm0]".to_string());
        }
    }

    for (index, (ci, cue)) in cue_indexes.into_iter().zip(cues.iter()).enumerate() {
        let trim = cue
            .get("trim_start_s")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let cue_duration = cue["duration_s"].as_f64().unwrap_or(0.0);
        let start = cue["start_s"].as_f64().unwrap_or(0.0);
        let gain = cue
            .get("gain_db")
            .and_then(Value::as_f64)
            .filter(|&v| v != 0.0)
            .unwrap_or(-7.0);
        let mut chain = format!(
            "[{ci}:a]aresample=48000,atrim=start={trim:.4}:duration={cue_duration:.4},asetpts=PTS-STARTPTS,volume={gain:.2}dB"
        );
        let fade_in = cue.get("fade_in_s").and_then(Value::as_f64).unwrap_or(0.0);
        let fade_out = cue.get("fade_out_s").and_then(Value::as_f64).unwrap_or(0.0);
        if fade_in != 0.0 {
            chain.push_str(&format!(",afade=t=in:st=0:d={fade_in:.4}"));
        }
        if fade_out != 0.0 {
            chain.push_str(&format!(
                ",afade=t=out:st={:.4}:d={fade_out:.4}",
                (cue_duration - fade_out).max(0.0)
            ));
        }
        let delay_ms = py_round_i64(start * 1000.0);
        chain.push_str(&format!(",adelay={delay_ms}:all=1[sfx{index}]"));
        filters.push(chain);
        mix_labels.push(format!("[sfx{index}]"));
    }

    if mix_labels.is_empty() {
        return Err(RpcError::value_error("audio mix has no tracks"));
    }
    let lufs = plan
        .get("mix")
        .and_then(|m| m.get("loudness_lufs"))
        .and_then(Value::as_f64)
        .filter(|&v| v != 0.0)
        .unwrap_or(-14.0);
    filters.push(format!(
        "{}amix=inputs={}:duration=longest:normalize=0,atrim=duration={duration:.4},alimiter=limit=0.95,loudnorm=I={lufs:.2}:TP=-1.0:LRA=11[outa]",
        mix_labels.join(""),
        mix_labels.len()
    ));
    let graph = filters.join(";");
    args.extend([
        "-filter_complex".to_string(),
        graph.clone(),
        "-map".to_string(),
        "0:v:0".to_string(),
        "-map".to_string(),
        "[outa]".to_string(),
        "-c:v".to_string(),
        "copy".to_string(),
        "-c:a".to_string(),
        "aac".to_string(),
        "-b:a".to_string(),
        "192k".to_string(),
        "-t".to_string(),
        format!("{duration:.4}"),
        "-movflags".to_string(),
        "+faststart".to_string(),
        output.to_string(),
    ]);
    Ok((args, graph))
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
            "tofu-media-audio-cues-{tag}-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[test]
    fn beat_grid_and_beat_alignment_enforce_bpm_observation_and_drift_thresholds() {
        let verified = beat_grid(Some(&json!({
            "bpm": 120.0,
            "offset_s": 0.5,
            "verified": true,
            "first_beat_valid": true,
            "beat_observations_s": [0.500, 1.002, 1.499, 2.001, 2.500]
        })))
        .expect("verified beat grid");
        assert_eq!(verified["verified"], json!(true));
        assert_eq!(verified["first_beat_valid"], json!(true));
        assert!(verified["max_residual_ms"].as_f64().unwrap() <= 3.0);

        // Bad BPM fails closed.
        let bad_bpm = beat_grid(Some(&json!({"bpm": 10.0}))).unwrap_err();
        assert_eq!(bad_bpm.error_type, "ValueError");
        assert_eq!(bad_bpm.message, "beat_grid bpm must be between 20 and 300");

        // Verified grid with <4 observations fails closed.
        let few_obs = beat_grid(Some(&json!({
            "bpm": 120.0,
            "verified": true,
            "first_beat_valid": true,
            "beat_observations_s": [0.0, 0.5, 1.0]
        })))
        .unwrap_err();
        assert_eq!(few_obs.error_type, "ValueError");
        assert_eq!(
            few_obs.message,
            "verified beat_grid requires at least 4 beat observations"
        );

        // Verified grid with large residual fails closed.
        let noisy = beat_grid(Some(&json!({
            "bpm": 120.0,
            "offset_s": 0.0,
            "verified": true,
            "first_beat_valid": true,
            "beat_observations_s": [0.0, 0.5, 1.0, 1.6]
        })))
        .unwrap_err();
        assert_eq!(noisy.error_type, "ValueError");
        assert!(
            noisy.message.contains("residual<=15ms"),
            "{}",
            noisy.message
        );

        // Beat alignment checks scene transition starts against verified grid.
        let scenes = vec![
            json!({"id": "s1", "timeline_start_s": 0.0, "transition_in_duration_s": 0.0}),
            json!({"id": "s2", "timeline_start_s": 2.01, "transition_in_duration_s": 0.3}),
            json!({"id": "s3", "timeline_start_s": 4.20, "transition_in_duration_s": 0.3}),
        ];
        let align = beat_alignment(&verified, &scenes, "audit", 30.0);
        assert_eq!(align["checked"], json!(2));
        assert_eq!(align["failed"], json!(1));
        assert_eq!(align["status"], json!("failed"));
        assert_eq!(align["items"][0]["ok"], json!(true));
        assert_eq!(align["items"][1]["ok"], json!(false));
    }

    #[test]
    fn normalise_audio_plan_stages_assets_refuses_escape_and_builds_mix_graph() {
        let dir = temp_dir("plan");
        let audio_dir = dir.join("audio");
        let stage_dir = dir.join("staged");
        std::fs::create_dir_all(&audio_dir).expect("audio dir");
        std::fs::write(audio_dir.join("bgm.wav"), b"RIFF-bgm").expect("write bgm");
        std::fs::write(audio_dir.join("hit.wav"), b"RIFF-hit").expect("write hit");

        let scenes = vec![json!({"id": "s1", "timeline_start_s": 0.0, "content_duration_s": 6.0})];
        let plan = json!({
            "version": AUDIO_CONTRACT_VERSION,
            "beat_sync_mode": "off",
            "bgm": {
                "asset": "audio/bgm.wav",
                "title": "Opening Pulse",
                "license": "CC-BY-4.0",
                "source_url": "https://example.com/bgm",
                "attribution": "Studio Demo",
                "gain_db": -12.0,
                "fade_in_s": 0.5,
                "fade_out_s": 1.0,
                "loop": true
            },
            "cues": [{
                "id": "impact-1",
                "kind": "impact",
                "asset": "audio/hit.wav",
                "license": "original",
                "scene_id": "s1",
                "progress": 0.5,
                "duration_s": 1.0,
                "gain_db": -6.0
            }]
        });

        let norm = normalise_audio_plan(
            &plan,
            &scenes,
            dir.to_str().unwrap(),
            stage_dir.to_str().unwrap(),
            6.0,
        )
        .expect("normalise valid plan");
        assert!(Path::new(norm["bgm"]["asset_path"].as_str().unwrap()).is_file());
        assert_eq!(norm["cues"][0]["start_s"], json!(3.0));

        let attr = format_audio_attribution(&norm);
        assert!(
            attr.contains("Opening Pulse") && attr.contains("Studio Demo"),
            "{attr}"
        );

        let (args, graph) = mix_args("ffmpeg", "v.mp4", "narr.wav", &norm, "out.mp4").expect("mix");
        assert!(args.contains(&"-stream_loop".to_string()));
        assert!(graph.contains("sidechaincompress"), "{graph}");
        assert!(graph.contains("adelay=3000:all=1"), "{graph}");
        assert!(graph.contains("amix=inputs=3"), "{graph}");

        // Empty tracks mix fails closed.
        let empty_err = mix_args(
            "ffmpeg",
            "v.mp4",
            "",
            &json!({"program_duration_s": 5.0}),
            "out.mp4",
        )
        .unwrap_err();
        assert_eq!(empty_err.error_type, "ValueError");
        assert_eq!(empty_err.message, "audio mix has no tracks");

        // Path traversal and remote URLs are strictly refused.
        let mut esc_plan = plan.clone();
        esc_plan["bgm"]["asset"] = json!("../../etc/passwd");
        let esc_err = normalise_audio_plan(
            &esc_plan,
            &scenes,
            dir.to_str().unwrap(),
            stage_dir.to_str().unwrap(),
            6.0,
        )
        .unwrap_err();
        assert_eq!(esc_err.error_type, "ValueError");
        assert!(
            esc_err.message.contains("escapes its plan directory"),
            "{}",
            esc_err.message
        );

        let mut remote_plan = plan.clone();
        remote_plan["bgm"]["asset"] = json!("https://example.com/bgm.wav");
        let rem_err = normalise_audio_plan(
            &remote_plan,
            &scenes,
            dir.to_str().unwrap(),
            stage_dir.to_str().unwrap(),
            6.0,
        )
        .unwrap_err();
        assert_eq!(rem_err.error_type, "ValueError");
        assert_eq!(
            rem_err.message,
            "audio assets must be local; runtime downloads are forbidden"
        );

        // CC-BY without attribution is refused.
        let mut no_attr = plan;
        no_attr["bgm"]["attribution"] = json!("");
        let attr_err = normalise_audio_plan(
            &no_attr,
            &scenes,
            dir.to_str().unwrap(),
            stage_dir.to_str().unwrap(),
            6.0,
        )
        .unwrap_err();
        assert_eq!(attr_err.error_type, "ValueError");
        assert!(attr_err
            .message
            .contains("CC-BY audio requires attribution text"));

        std::fs::remove_dir_all(&dir).expect("cleanup");
    }
}
