//! Pure-Rust `video_analysis` domain module (`va_*` RPC operations).
//!
//! Owns container magic-byte sniffing, config/threshold normalization, bounded
//! stale-scratch scanning, registry record planning & durable asset manifest
//! resolution, frame sampling/thinning/scene-cut merging/ffmpeg argv assembly,
//! audio extraction planning & status envelopes, visual storyboard batching &
//! prompt/response handling, pipeline probe validation & projection, and
//! on-demand `inspect_video` validation/staging/windowing/rendering.

mod audio;
mod caption;
mod config;
mod frames;
mod inspect;
mod pipeline;
mod store;

use serde_json::Value;

use crate::error::{CoreUtilsError, CoreUtilsResult};
use crate::rpc::RpcState;

pub const OP_NAMES: &[&str] = &[
    "va_sniff_video_container",
    "va_sniff_audio_container",
    "va_parse_bool_flag",
    "va_parse_scratch_ttl",
    "va_parse_scene_threshold",
    "va_frame_target_for_duration",
    "va_write_scratch_owner",
    "va_read_scratch_owner",
    "va_scan_stale_scratch",
    "va_resolve_scratch_root",
    "va_store_create_record_plan",
    "va_store_lookup_record",
    "va_store_merge_record",
    "va_store_build_asset_manifest",
    "va_store_resolve_owned_asset",
    "va_fmt_video_ts",
    "va_thin_indices",
    "va_merge_scene_extras",
    "va_build_scene_scan_cmd",
    "va_parse_scene_cuts",
    "va_build_uniform_extract_cmd",
    "va_collect_uniform_frames",
    "va_build_single_frame_cmd",
    "va_persist_frames",
    "va_audio_extract_plan",
    "va_audio_build_result",
    "va_rank_vision_slots",
    "va_storyboard_avg_bytes",
    "va_storyboard_plan",
    "va_storyboard_build_batch",
    "va_storyboard_parse_batch",
    "va_videos_dir",
    "va_pipeline_validate_probe",
    "va_pipeline_project_completion",
    "va_inspect_preflight",
    "va_inspect_stage",
    "va_inspect_plan_window",
    "va_inspect_check_frames",
    "va_inspect_render_result",
];

pub(crate) fn fmt_video_ts(seconds: f64) -> String {
    let s = if seconds.is_nan() || seconds <= 0.0 {
        0_u64
    } else {
        seconds.trunc() as u64
    };
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, (s % 3600) / 60, s % 60)
    } else {
        format!("{:02}:{:02}", s / 60, s % 60)
    }
}

pub(crate) fn round2(v: f64) -> f64 {
    let r = (v * 100.0).round_ties_even() / 100.0;
    if r == 0.0 {
        0.0
    } else {
        r
    }
}

pub(crate) fn fmt_g(v: f64) -> String {
    if v.is_nan() {
        return "nan".into();
    }
    if v.is_infinite() {
        return if v.is_sign_negative() {
            "-inf".into()
        } else {
            "inf".into()
        };
    }
    if v == 0.0 {
        return "0".into();
    }
    let sign = if v.is_sign_negative() { "-" } else { "" };
    let abs = v.abs();
    let sci = format!("{abs:.5e}");
    let Some((mantissa_raw, exp_raw)) = sci.split_once('e') else {
        return format!("{v}");
    };
    let exp: i32 = exp_raw.parse().unwrap_or(0);
    let digits: String = mantissa_raw.chars().filter(|&c| c != '.').collect();
    if (-4..6).contains(&exp) {
        if exp < 0 {
            let leading = (-exp - 1) as usize;
            let frac = format!("{}{digits}", "0".repeat(leading));
            let trimmed = frac.trim_end_matches('0');
            if trimmed.is_empty() {
                format!("{sign}0")
            } else {
                format!("{sign}0.{trimmed}")
            }
        } else {
            let int_len = (exp + 1) as usize;
            let int_part = &digits[..int_len.min(digits.len())];
            let frac_part = digits[int_len.min(digits.len())..].trim_end_matches('0');
            if frac_part.is_empty() {
                format!("{sign}{int_part}")
            } else {
                format!("{sign}{int_part}.{frac_part}")
            }
        }
    } else {
        let first = &digits[..1];
        let rest = digits[1..].trim_end_matches('0');
        let exp_sign = if exp >= 0 { '+' } else { '-' };
        let exp_abs = exp.unsigned_abs();
        if rest.is_empty() {
            format!("{sign}{first}e{exp_sign}{exp_abs:02}")
        } else {
            format!("{sign}{first}.{rest}e{exp_sign}{exp_abs:02}")
        }
    }
}

pub(crate) fn json_as_i64_loose(val: Option<&Value>) -> i64 {
    let Some(v) = val else {
        return 0;
    };
    if let Some(i) = v.as_i64() {
        return i;
    }
    if let Some(u) = v.as_u64() {
        return i64::try_from(u).unwrap_or(0);
    }
    if let Some(f) = v.as_f64() {
        return f as i64;
    }
    if let Some(s) = v.as_str() {
        return s.trim().parse::<i64>().unwrap_or(0);
    }
    0
}

pub fn dispatch(_state: &mut RpcState, op: &str, payload: &Value) -> CoreUtilsResult<Value> {
    match op {
        "va_sniff_video_container" => config::op_sniff_video_container(payload),
        "va_sniff_audio_container" => config::op_sniff_audio_container(payload),
        "va_parse_bool_flag" => config::op_parse_bool_flag(payload),
        "va_parse_scratch_ttl" => config::op_parse_scratch_ttl(payload),
        "va_parse_scene_threshold" => config::op_parse_scene_threshold(payload),
        "va_frame_target_for_duration" => config::op_frame_target_for_duration(payload),
        "va_write_scratch_owner" => config::op_write_scratch_owner(payload),
        "va_read_scratch_owner" => config::op_read_scratch_owner(payload),
        "va_scan_stale_scratch" => config::op_scan_stale_scratch(payload),
        "va_resolve_scratch_root" => config::op_resolve_scratch_root(payload),
        "va_store_create_record_plan" => store::op_create_record_plan(payload),
        "va_store_lookup_record" => store::op_lookup_record(payload),
        "va_store_merge_record" => store::op_merge_record(payload),
        "va_store_build_asset_manifest" => store::op_build_asset_manifest(payload),
        "va_store_resolve_owned_asset" => store::op_resolve_owned_asset(payload),
        "va_fmt_video_ts" => frames::op_fmt_video_ts(payload),
        "va_thin_indices" => frames::op_thin_indices(payload),
        "va_merge_scene_extras" => frames::op_merge_scene_extras(payload),
        "va_build_scene_scan_cmd" => frames::op_build_scene_scan_cmd(payload),
        "va_parse_scene_cuts" => frames::op_parse_scene_cuts(payload),
        "va_build_uniform_extract_cmd" => frames::op_build_uniform_extract_cmd(payload),
        "va_collect_uniform_frames" => frames::op_collect_uniform_frames(payload),
        "va_build_single_frame_cmd" => frames::op_build_single_frame_cmd(payload),
        "va_persist_frames" => frames::op_persist_frames(payload),
        "va_audio_extract_plan" => audio::op_extract_plan(payload),
        "va_audio_build_result" => audio::op_build_result(payload),
        "va_rank_vision_slots" => caption::op_rank_vision_slots(payload),
        "va_storyboard_avg_bytes" => caption::op_avg_frame_bytes(payload),
        "va_storyboard_plan" => caption::op_storyboard_plan(payload),
        "va_storyboard_build_batch" => caption::op_storyboard_build_batch(payload),
        "va_storyboard_parse_batch" => caption::op_storyboard_parse_batch(payload),
        "va_videos_dir" => pipeline::op_videos_dir(payload),
        "va_pipeline_validate_probe" => pipeline::op_validate_probe(payload),
        "va_pipeline_project_completion" => pipeline::op_project_completion(payload),
        "va_inspect_preflight" => inspect::op_preflight(payload),
        "va_inspect_stage" => inspect::op_stage(payload),
        "va_inspect_plan_window" => inspect::op_plan_window(payload),
        "va_inspect_check_frames" => inspect::op_check_frames(payload),
        "va_inspect_render_result" => inspect::op_render_result(payload),
        _ => Err(CoreUtilsError::value_error(format!(
            "unknown video_analysis op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_fmt_video_ts_and_fmt_g() {
        assert_eq!(fmt_video_ts(0.0), "00:00");
        assert_eq!(fmt_video_ts(65.4), "01:05");
        assert_eq!(fmt_video_ts(599.9), "09:59");
        assert_eq!(fmt_video_ts(3600.0), "1:00:00");
        assert_eq!(fmt_video_ts(-5.0), "00:00");

        assert_eq!(fmt_g(10.0), "10");
        assert_eq!(fmt_g(29.97), "29.97");
        assert_eq!(fmt_g(23.976024), "23.976");
        assert_eq!(fmt_g(0.5), "0.5");
        assert_eq!(fmt_g(0.0001), "0.0001");
        assert_eq!(fmt_g(0.00001), "1e-05");
        assert_eq!(fmt_g(1_000_000.0), "1e+06");
        assert_eq!(fmt_g(0.0), "0");
    }

    #[test]
    fn test_all_op_names_have_va_prefix_and_dispatch() {
        let mut state = RpcState::new();
        for op in OP_NAMES {
            assert!(op.starts_with("va_"), "op must start with va_: {op}");
        }
        let ts = dispatch(&mut state, "va_fmt_video_ts", &json!({"seconds": 65.4})).unwrap();
        assert_eq!(ts, "01:05");
        assert!(dispatch(&mut state, "va_nonexistent", &json!({})).is_err());
    }
}
