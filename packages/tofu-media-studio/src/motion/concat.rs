use crate::common::{py_round, py_round_i64, py_str_or_empty, RpcError};
use crate::slides::pptd::py_repr_str;
use serde_json::{json, Value};

const XFADE_NAMES: &[&str] = &[
    "fade",
    "wipeleft",
    "wiperight",
    "wipeup",
    "wipedown",
    "slideleft",
    "slideright",
    "slideup",
    "slidedown",
];

pub fn uniform_spec(probes: &[Value]) -> bool {
    if probes.is_empty()
        || probes
            .iter()
            .any(|p| p.as_object().is_none_or(|m| m.is_empty()))
    {
        return false;
    }
    let first = &probes[0];
    let f_codec = first.get("codec");
    let f_w = first.get("width");
    let f_h = first.get("height");
    let f_fps = first.get("fps").and_then(Value::as_f64).unwrap_or(0.0);
    for p in probes {
        if p.get("has_audio").and_then(Value::as_bool).unwrap_or(false) {
            return false;
        }
        let fps = p.get("fps").and_then(Value::as_f64).unwrap_or(0.0);
        if p.get("codec") != f_codec
            || p.get("width") != f_w
            || p.get("height") != f_h
            || (fps - f_fps).abs() > 0.6
        {
            return false;
        }
    }
    true
}

pub fn normalise_transitions(
    transitions: Option<&Value>,
    count: usize,
) -> Result<Vec<Value>, RpcError> {
    let expected = count.saturating_sub(1);
    let Some(val) = transitions.filter(|v| !v.is_null()) else {
        return Ok(vec![json!({"duration_s": 0.0, "ffmpeg": ""}); expected]);
    };
    let Some(arr) = val.as_array() else {
        return Err(RpcError::value_error(format!(
            "transitions must contain exactly {expected} boundary entries"
        )));
    };
    if arr.len() != expected {
        return Err(RpcError::value_error(format!(
            "transitions must contain exactly {expected} boundary entries"
        )));
    }
    let mut out = Vec::with_capacity(expected);
    for (idx_zero, raw) in arr.iter().enumerate() {
        let index = idx_zero + 1;
        let dur_raw = raw.as_object().and_then(|m| m.get("duration_s"));
        let duration = match dur_raw {
            None | Some(Value::Null) => 0.0,
            Some(Value::Number(n)) => n
                .as_f64()
                .ok_or_else(|| {
                    RpcError::value_error(format!("transition #{index} has invalid duration"))
                })?
                .max(0.0),
            Some(Value::String(s)) if s.is_empty() => 0.0,
            Some(Value::String(s)) => s
                .trim()
                .parse::<f64>()
                .map_err(|_| {
                    RpcError::value_error(format!("transition #{index} has invalid duration"))
                })?
                .max(0.0),
            Some(Value::Bool(b)) => {
                if *b {
                    1.0
                } else {
                    0.0
                }
            }
            _ => {
                return Err(RpcError::value_error(format!(
                    "transition #{index} has invalid duration"
                )))
            }
        };
        let name = raw
            .as_object()
            .map(|m| py_str_or_empty(m.get("ffmpeg")))
            .unwrap_or_default();
        if duration > 0.8 {
            return Err(RpcError::value_error(format!(
                "transition #{index} exceeds the 0.8s overlap ceiling"
            )));
        }
        if duration != 0.0 && !XFADE_NAMES.contains(&name.as_str()) {
            return Err(RpcError::value_error(format!(
                "transition #{index} has unsupported xfade {}",
                py_repr_str(&name)
            )));
        }
        out.push(json!({
            "duration_s": py_round(duration, 4),
            "ffmpeg": name,
        }));
    }
    Ok(out)
}

pub fn transition_args(
    ffmpeg: &str,
    inputs: &[String],
    probes: &[Value],
    transitions: &[Value],
    tmp_out: &str,
) -> Result<(Vec<String>, f64), RpcError> {
    let first = &probes[0];
    let width = first["width"].as_i64().unwrap_or(0);
    let height = first["height"].as_i64().unwrap_or(0);
    let fps_raw = first
        .get("fps")
        .and_then(Value::as_f64)
        .filter(|&v| v != 0.0)
        .unwrap_or(30.0);
    let fps = py_round_i64(fps_raw).max(1);
    let mut args = vec![ffmpeg.to_string(), "-y".to_string()];
    for path in inputs {
        args.push("-i".to_string());
        args.push(path.clone());
    }
    let mut filters = Vec::new();
    for index in 0..inputs.len() {
        filters.push(format!(
            "[{index}:v]settb=AVTB,setpts=PTS-STARTPTS,scale={width}:{height},setsar=1,fps={fps},format=yuv420p[v{index}]"
        ));
    }
    let mut current = "v0".to_string();
    let mut current_duration = probes[0]
        .get("duration")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    for (idx_zero, transition) in transitions.iter().enumerate() {
        let index = idx_zero + 1;
        let incoming_duration = probes[index]
            .get("duration")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let overlap = transition["duration_s"].as_f64().unwrap_or(0.0);
        let out_lbl = format!("vx{index}");
        if overlap != 0.0 {
            if overlap >= current_duration.min(incoming_duration) {
                return Err(RpcError::value_error(format!(
                    "transition #{index} duration {overlap:.3}s exceeds a clip"
                )));
            }
            let offset = current_duration - overlap;
            let ff = py_str_or_empty(transition.get("ffmpeg"));
            filters.push(format!(
                "[{current}][v{index}]xfade=transition={ff}:duration={overlap:.4}:offset={offset:.4}[{out_lbl}]"
            ));
            current_duration += incoming_duration - overlap;
        } else {
            filters.push(format!(
                "[{current}][v{index}]concat=n=2:v=1:a=0[{out_lbl}]"
            ));
            current_duration += incoming_duration;
        }
        current = out_lbl;
    }
    args.extend([
        "-filter_complex".to_string(),
        filters.join(";"),
        "-map".to_string(),
        format!("[{current}]"),
        "-an".to_string(),
        "-r".to_string(),
        fps.to_string(),
        "-c:v".to_string(),
        "libx264".to_string(),
        "-pix_fmt".to_string(),
        "yuv420p".to_string(),
        "-crf".to_string(),
        "18".to_string(),
        "-preset".to_string(),
        "medium".to_string(),
        "-movflags".to_string(),
        "+faststart".to_string(),
        tmp_out.to_string(),
    ]);
    Ok((args, current_duration))
}

pub fn escape_filter_path(path: &str) -> String {
    path.replace('\\', "\\\\")
        .replace(':', "\\:")
        .replace('\'', "\\'")
}

pub fn font_burn_failed(stderr: &str) -> bool {
    stderr.contains("failed to find any fallback")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_filter_path_and_uniform_spec_enforce_ffmpeg_safety_and_codec_parity() {
        assert_eq!(
            escape_filter_path(r"C:\work\o'clock:sub\a.ass"),
            r"C\:\\work\\o\'clock\:sub\\a.ass"
        );
        assert!(font_burn_failed("libass: failed to find any fallback font"));
        assert!(!font_burn_failed("libass: loaded Inter"));

        let a = json!({"codec": "h264", "width": 1080, "height": 1920, "fps": 30.0, "has_audio": false});
        let b = json!({"codec": "h264", "width": 1080, "height": 1920, "fps": 29.97, "has_audio": false});
        assert!(uniform_spec(&[a.clone(), b.clone()]));

        // Audio stream present or fps drift breaks stream-copy uniformity.
        let with_audio =
            json!({"codec": "h264", "width": 1080, "height": 1920, "fps": 30.0, "has_audio": true});
        assert!(!uniform_spec(&[a.clone(), with_audio]));
        let wrong_fps = json!({"codec": "h264", "width": 1080, "height": 1920, "fps": 24.0, "has_audio": false});
        assert!(!uniform_spec(&[a, wrong_fps]));
    }

    #[test]
    fn normalise_transitions_and_transition_args_enforce_ceilings_and_compute_output_duration() {
        let defaulted = normalise_transitions(None, 3).expect("default cuts");
        assert_eq!(defaulted.len(), 2);
        assert_eq!(defaulted[0]["duration_s"], json!(0.0));

        let bad_count = normalise_transitions(Some(&json!([])), 3).unwrap_err();
        assert_eq!(bad_count.error_type, "ValueError");
        assert_eq!(
            bad_count.message,
            "transitions must contain exactly 2 boundary entries"
        );

        let too_long =
            normalise_transitions(Some(&json!([{"duration_s": 0.9, "ffmpeg": "fade"}])), 2)
                .unwrap_err();
        assert_eq!(too_long.error_type, "ValueError");
        assert!(too_long
            .message
            .contains("exceeds the 0.8s overlap ceiling"));

        let bad_name =
            normalise_transitions(Some(&json!([{"duration_s": 0.3, "ffmpeg": "starwipe"}])), 2)
                .unwrap_err();
        assert_eq!(bad_name.error_type, "ValueError");
        assert!(bad_name.message.contains("unsupported xfade 'starwipe'"));

        let probes = vec![
            json!({"width": 1080, "height": 1920, "fps": 30.0, "duration": 4.0}),
            json!({"width": 1080, "height": 1920, "fps": 30.0, "duration": 3.0}),
        ];
        let trans = normalise_transitions(Some(&json!([{"duration_s": 0.4, "ffmpeg": "fade"}])), 2)
            .expect("valid fade");
        let (args, total_dur) = transition_args(
            "ffmpeg",
            &["a.mp4".to_string(), "b.mp4".to_string()],
            &probes,
            &trans,
            "out.mp4",
        )
        .expect("build args");
        assert!((total_dur - 6.6).abs() < 1e-6);
        let filter_idx = args.iter().position(|a| a == "-filter_complex").unwrap();
        assert!(
            args[filter_idx + 1].contains("xfade=transition=fade:duration=0.4000:offset=3.6000"),
            "{}",
            args[filter_idx + 1]
        );

        // Transition longer than incoming clip fails closed.
        let short_probes = vec![
            json!({"width": 1080, "height": 1920, "fps": 30.0, "duration": 4.0}),
            json!({"width": 1080, "height": 1920, "fps": 30.0, "duration": 0.3}),
        ];
        let exceed = transition_args(
            "ffmpeg",
            &["a.mp4".to_string(), "b.mp4".to_string()],
            &short_probes,
            &trans,
            "out.mp4",
        )
        .unwrap_err();
        assert_eq!(exceed.error_type, "ValueError");
        assert!(
            exceed.message.contains("exceeds a clip"),
            "{}",
            exceed.message
        );
    }
}
