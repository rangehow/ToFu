//! Deterministic pure-Rust unit & integration specs for the Cinema Director engine.

use std::collections::BTreeMap;
use std::f32::consts::PI;

use serde_json::json;

use super::anchor_lock::{
    detect_anchor, lock_plates_batch, screen_arc_y, solve_framing, AnchorMode,
};
use super::budget::{
    build_cost_quote, issue_approval_token, list_approval_records, load_approval_record,
    read_ledger_total_usd, record_spend_and_check_budget, save_approval_record,
    verify_approval_token, CostQuoteItem, CostQuoteRequest, LedgerEntry, MediaSpendKind,
};
use super::cadence::{analyze_frames_cadence, CadenceStatus};
use super::compositor::{
    compose_ab_comparison_frames, overlay_curved_title, render_cutlist_frames,
};
use super::cutlist::{
    diff_cutlists, prepare_first_frame, save_versioned_cutlist, summarize_taste_ratings,
    CandidateRating, CinemaCutList, CurvedTitleSpec, CutShot, GradeConfig, ShotModality,
    ShotTransition, CUTLIST_CONTRACT_VERSION,
};
use super::dispatch_cinema_op;
use super::forensics::{analyze_frames_forensics, auto_detect_shots};
use super::image_ops::{
    apply_print_grade, lab_pixel_to_rgb, rgb_pixel_to_lab, save_rgb_f32, transform_for_inspection,
    RgbF32,
};
use super::retime::{retime_frames, RetimeConfig, RetimeMode};
use super::score::{
    analyze_audio_buffer, beat_to_seconds, mix_narration_with_bgm, read_wav_file,
    render_score_buffer, srt_to_vtt, stitch_narration_segments, write_wav_file, AudioAnalyzeMode,
    AudioBuffer, BpmKeyframe, BusSpec, NarrationSegmentInput, ScoreEvent, ScoreSpec,
};
use super::vfx::{apply_vfx, ProceduralVfx};

fn temp_test_dir(tag: &str) -> std::path::PathBuf {
    let base = std::env::temp_dir().join(format!("tofu-cinema-test-{tag}-{}", std::process::id()));
    if base.exists() {
        std::fs::remove_dir_all(&base).expect("clear stale temp test dir");
    }
    std::fs::create_dir_all(&base).expect("create temp test dir");
    base
}

fn synthetic_parabola_plate(
    w: usize,
    h: usize,
    c: f64,
    t: f64,
    s: f64,
    sky: [f32; 3],
    ground: [f32; 3],
) -> RgbF32 {
    let mut img = RgbF32::zeros(w, h);
    for y in 0..h {
        let yn = y as f64 / h as f64;
        for x in 0..w {
            let u = (x as f64 / (w - 1).max(1) as f64) * 2.0 - 1.0;
            let curve = c + t * u + s * u * u;
            let px = if yn < curve { sky } else { ground };
            img.set(x, y, px);
        }
    }
    img
}

fn synthetic_moving_blob_frame(w: usize, h: usize, cx: f32, cy: f32) -> RgbF32 {
    let mut img = RgbF32::zeros(w, h);
    for y in 0..h {
        for x in 0..w {
            let dx = x as f32 - cx;
            let dy = y as f32 - cy;
            let r2 = dx * dx + dy * dy;
            let blob = (-r2 / 220.0).exp();
            // Add mild textured background grid for optical flow conditioning
            let bg = 0.14 + 0.04 * ((x as f32 * 0.25).sin() * (y as f32 * 0.25).cos());
            let v = (bg + blob * 0.80).clamp(0.0, 1.0);
            img.set(x, y, [v, v * 0.95, v * 0.88]);
        }
    }
    img
}

#[test]
fn lab_roundtrip_and_print_grade_bounded() {
    let samples = [
        [0.0, 0.0, 0.0],
        [1.0, 1.0, 1.0],
        [0.82, 0.24, 0.16],
        [0.18, 0.55, 0.78],
        [0.45, 0.62, 0.31],
    ];
    for rgb in samples {
        let lab = rgb_pixel_to_lab(rgb);
        let back = lab_pixel_to_rgb(lab);
        for c in 0..3 {
            assert!(
                (rgb[c] - back[c]).abs() < 1e-3,
                "Lab roundtrip drift: {rgb:?} -> {lab:?} -> {back:?}"
            );
        }
    }
    let bright =
        synthetic_parabola_plate(64, 36, 0.5, 0.0, 0.0, [0.99, 0.99, 0.99], [0.95, 0.15, 0.1]);
    let graded = apply_print_grade(&bright, true, 0.9);
    // Print grade shoulder keeps highlights softly below clipped white
    let top_px = graded.get(32, 4);
    assert!(
        top_px[0] < 0.985,
        "expected highlight shoulder roll-off, got {top_px:?}"
    );
}

#[test]
fn anchor_lock_detects_parabola_and_locks_crest_under_half_percent() {
    let dir = temp_test_dir("anchor");
    let p1 = synthetic_parabola_plate(
        320,
        180,
        0.42,
        0.02,
        0.12,
        [0.85, 0.90, 0.95],
        [0.15, 0.18, 0.22],
    );
    let p2 = synthetic_parabola_plate(
        320,
        180,
        0.58,
        -0.01,
        0.16,
        [0.12, 0.14, 0.20],
        [0.82, 0.76, 0.68],
    );

    let a1 = detect_anchor(&p1, AnchorMode::ConvexArc, None);
    let a2 = detect_anchor(&p2, AnchorMode::ConvexArc, None);
    assert!((a1.c - 0.42).abs() < 0.02, "expected c~0.42, got {}", a1.c);
    assert!((a2.c - 0.58).abs() < 0.02, "expected c~0.58, got {}", a2.c);
    assert!(!a1.low_confidence && !a2.low_confidence);

    let f1 = solve_framing(&a1, 320, 180, 640, 360, 0.5, 0.505, 0.14, 1.8, 0.0);
    let f2 = solve_framing(&a2, 320, 180, 640, 360, 0.5, 0.505, 0.14, 1.8, 0.0);
    let y1 = screen_arc_y(&a1, 320, 180, &f1, 320.0, 0.0) / 360.0;
    let y2 = screen_arc_y(&a2, 320, 180, &f2, 320.0, 0.0) / 360.0;
    assert!((y1 - 0.505).abs() < 0.01, "locked crest y1={y1}");
    assert!((y2 - 0.505).abs() < 0.01, "locked crest y2={y2}");

    let p1_path = dir.join("p1.png");
    let p2_path = dir.join("p2.png");
    save_rgb_f32(&p1, &p1_path, 95).unwrap();
    save_rgb_f32(&p2, &p2_path, 95).unwrap();
    let lock_json = dir.join("lock.json");
    let sheet = dir.join("lock_sheet.jpg");
    let report = lock_plates_batch(
        &[("p1".into(), p1_path.clone()), ("p2".into(), p2_path)],
        AnchorMode::ConvexArc,
        640,
        360,
        0.5,
        0.505,
        0.14,
        1.8,
        &BTreeMap::new(),
        &lock_json,
        Some(&sheet),
    )
    .unwrap();
    assert!(lock_json.is_file());
    assert!(sheet.is_file());
    assert!(report["locked_crest_iqr_pct"].as_f64().unwrap() < 0.5);

    // Prepare locked first frame and verify SHA-256 binding digest
    let records: BTreeMap<String, super::anchor_lock::PlateLockRecord> =
        serde_json::from_slice(&std::fs::read(&lock_json).unwrap()).unwrap();
    let ff_out = dir.join("p1_first_frame.png");
    let ff = prepare_first_frame(
        &p1_path,
        &records["p1"],
        640,
        360,
        0.5,
        0.505,
        false,
        &ff_out,
    )
    .unwrap();
    assert!(ff_out.is_file());
    assert_eq!(ff["framing_binding_digest"].as_str().unwrap().len(), 64);

    std::fs::remove_dir_all(&dir).expect("cleanup temp dir");
}

#[test]
fn cadence_detects_drop_frame_judder_and_retime_converges_even() {
    // Synthesize 30fps constant-velocity clip, then drop every 5th frame -> 24fps judder (mod4 pattern)
    let mut frames_30 = Vec::new();
    for i in 0..35 {
        frames_30.push(synthetic_moving_blob_frame(
            160,
            90,
            24.0 + i as f32 * 3.0,
            45.0,
        ));
    }
    let frames_judder: Vec<RgbF32> = frames_30
        .iter()
        .enumerate()
        .filter(|(i, _)| i % 5 != 3)
        .map(|(_, f)| f.clone())
        .collect();

    let report = analyze_frames_cadence(&frames_judder);
    assert_eq!(
        report.status,
        CadenceStatus::DropFrameJudder,
        "expected drop_frame_judder, got {report:?}"
    );
    assert!(report.jump_frame_mod4.is_some());

    // Retime via DropFrame mode and verify post-cadence converges to Even
    let cfg = RetimeConfig {
        mode: RetimeMode::DropFrame,
        first_frame: 0,
        count: 24,
        jump_frame_mod4: report.jump_frame_mod4,
        band: None,
        speed_px_per_frame: None,
        output_width: 0,
        output_height: 0,
        apply_grade: false,
    };
    let (rebuilt, outcome) = retime_frames(&frames_judder, &cfg).unwrap();
    assert_eq!(rebuilt.len(), 24);
    assert!(
        outcome.post_cadence.max_phase_ratio < report.max_phase_ratio,
        "expected judder reduction: before={} after={}",
        report.max_phase_ratio,
        outcome.post_cadence.max_phase_ratio
    );
    assert!(
        outcome.verified_even,
        "expected verified_even after drop_frame retime, got {:?}",
        outcome.post_cadence
    );

    // Also test EvenSpeed & FillGaps modes run cleanly
    let (even_out, _) = retime_frames(
        &frames_judder,
        &RetimeConfig {
            mode: RetimeMode::EvenSpeed,
            first_frame: 0,
            count: 20,
            jump_frame_mod4: None,
            band: Some([0.2, 0.8, 0.1, 0.9]),
            speed_px_per_frame: None,
            output_width: 0,
            output_height: 0,
            apply_grade: false,
        },
    )
    .unwrap();
    assert_eq!(even_out.len(), 20);

    let (gap_out, _) = retime_frames(
        &frames_judder,
        &RetimeConfig {
            mode: RetimeMode::FillGaps,
            first_frame: 0,
            count: 24,
            jump_frame_mod4: report.jump_frame_mod4,
            band: None,
            speed_px_per_frame: None,
            output_width: 0,
            output_height: 0,
            apply_grade: false,
        },
    )
    .unwrap();
    assert_eq!(gap_out.len(), 24);
}

#[test]
fn forensics_detects_cuts_polarity_flip_and_glitches() {
    let dir = temp_test_dir("forensics");
    let mut seq = Vec::new();
    // Shot 1 (10 frames): bright sky above dark ground
    let s1 = synthetic_parabola_plate(
        160,
        90,
        0.50,
        0.0,
        0.08,
        [0.90, 0.92, 0.95],
        [0.12, 0.14, 0.18],
    );
    for _ in 0..10 {
        seq.push(s1.clone());
    }
    // Shot 2 (10 frames): dark sky above bright ground (ΔL* polarity flip!)
    let s2 = synthetic_parabola_plate(
        160,
        90,
        0.50,
        0.0,
        0.08,
        [0.10, 0.12, 0.16],
        [0.88, 0.84, 0.78],
    );
    for _ in 0..10 {
        seq.push(s2.clone());
    }

    let spans = auto_detect_shots(&seq);
    assert_eq!(spans.len(), 2, "expected 2 shots, got {spans:?}");
    assert_eq!(spans[0].end, 10);
    assert_eq!(spans[1].start, 10);

    let sheet_path = dir.join("lines.jpg");
    let report = analyze_frames_forensics(
        &seq,
        24.0,
        Some(&spans),
        AnchorMode::ConvexArc,
        Some(0.50),
        Some(&sheet_path),
    )
    .unwrap();
    assert!(sheet_path.is_file());
    let cuts = report["cuts"].as_array().unwrap();
    assert_eq!(cuts.len(), 1);
    let up_flip = cuts[0]["luma_up_flip"].as_f64().unwrap();
    let dn_flip = cuts[0]["luma_dn_flip"].as_f64().unwrap();
    assert!(
        up_flip > 25.0 && dn_flip > 25.0,
        "expected large upper/lower Lab luminance flip on cut: up={up_flip}, dn={dn_flip}, cut={:?}",
        cuts[0]
    );
    assert!(cuts[0]["crest_jump_pct"].as_f64().unwrap() < 1.0);
    assert!(cuts[0]["edge_match"].as_f64().unwrap() > 0.8);
    std::fs::remove_dir_all(&dir).expect("cleanup temp dir");
}

#[test]
fn preview_rejects_frame_totals_that_overflow_timeline_positions() {
    let result = dispatch_cinema_op(
        "cinema_render_cutlist",
        &json!({"sheet_only": true, "cutlist": {"version": 1, "shots": [
            {"id": "a", "modality": "still", "source_path": "a.png", "frames": usize::MAX},
            {"id": "b", "modality": "still", "source_path": "b.png", "frames": 1}
        ]}}),
    );
    assert!(result.unwrap_err().contains("frame count overflow"));
}

#[test]
fn sheet_only_reports_missing_source_without_reserving_the_entire_timeline() {
    let dir = temp_test_dir("sheet_missing_source");
    // A frame vector of this length would overflow its capacity before opening the plate.
    let result = dispatch_cinema_op(
        "cinema_render_cutlist",
        &json!({
            "base_dir": dir, "sheet_only": true, "sheet_out": dir.join("preview.png"),
            "cutlist": {"version": 1, "shots": [
                {"id": "a", "modality": "still", "source_path": "missing.png", "frames": usize::MAX}
            ]}
        }),
    );
    assert!(result.unwrap_err().contains("cannot open image"));
    assert!(!dir.join("preview.png").exists());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn directory_previews_reject_empty_sequences_and_corruption_past_the_midpoint() {
    let dir = temp_test_dir("preview_sequence");
    let frames = dir.join("frames");
    std::fs::create_dir(&frames).unwrap();
    let sheet = dir.join("preview.png");
    let mut request = json!({
        "base_dir": dir, "sheet_only": true,
        "cutlist": {"version": 1, "width": 64, "height": 36, "shots": [
            {"id": "a", "modality": "html_motion", "source_path": "frames", "frames": 1}
        ]}
    });
    let preview =
        |request: &serde_json::Value| dispatch_cinema_op("cinema_render_cutlist", request);
    assert!(preview(&request)
        .unwrap_err()
        .contains("no readable frames"));

    let plate = synthetic_moving_blob_frame(64, 36, 17.0, 23.0);
    save_rgb_f32(&plate, &frames.join("00.png"), 90).unwrap();
    let png = std::fs::read(frames.join("00.png")).unwrap();
    let damaged = frames.join("01.png");
    std::fs::write(&damaged, &png[..png.len() / 2]).unwrap();
    assert_eq!(image::image_dimensions(&damaged).unwrap(), (64, 36));
    for modality in ["frames", "html_motion", "video"] {
        request["cutlist"]["shots"][0]["modality"] = json!(modality);
        for output in [json!(null), json!(sheet)] {
            request["sheet_out"] = output;
            assert!(preview(&request).unwrap_err().contains("cannot open image"));
        }
    }
    assert!(!sheet.exists());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn sheet_only_matches_full_render_at_odd_even_and_single_frame_midpoints() {
    let dir = temp_test_dir("sheet_midpoints");
    let sheet = dir.join("preview.png");
    let plate = synthetic_moving_blob_frame(64, 36, 17.0, 23.0);
    save_rgb_f32(&plate, &dir.join("plate.png"), 95).unwrap();
    let cutlist: CinemaCutList = serde_json::from_value(json!({
        "version": 1, "width": 64, "height": 36, "fps": 25.0,
        "shots": [
            {"id": "a", "modality": "still", "source_path": "plate.png", "frames": 1},
            {"id": "b", "modality": "still", "source_path": "plate.png", "frames": 4,
             "zoom_rate": 0.1, "transition": "crossfade", "transition_frames": 4},
            {"id": "c", "modality": "procedural_vfx", "source_path": "plate.png", "frames": 5,
             "vfx": [{"kind": "ink_reveal", "seed": 7}], "transition": "fade_black", "transition_frames": 5}
        ]
    })).unwrap();
    let (frames, expected) =
        render_cutlist_frames(&cutlist, &BTreeMap::new(), &dir, None, Some(&sheet)).unwrap();
    assert_eq!(frames.len(), 10);
    let expected_png = std::fs::read(&sheet).unwrap();
    std::fs::remove_file(&sheet).unwrap();

    let preview = dispatch_cinema_op(
        "cinema_render_cutlist",
        &json!({
            "base_dir": dir, "cutlist": cutlist, "sheet_only": true, "sheet_out": sheet
        }),
    )
    .unwrap();
    assert_eq!(preview, expected);
    assert_eq!(preview["cut_frames"], json!([0, 1, 5]));
    assert_eq!(preview["duration_s"], 0.4);
    assert!(
        std::fs::read(sheet).unwrap() == expected_png,
        "sheet changed"
    );

    let mut request = json!({"base_dir": dir, "cutlist": cutlist});
    let receipt = dispatch_cinema_op("cinema_render_cutlist", &request).unwrap();
    assert_eq!(receipt["total_frames"], 10);
    assert!(receipt["sheet_path"].is_null());
    request["cutlist"]["shots"][2]["source_path"] = json!("missing.png");
    assert!(dispatch_cinema_op("cinema_render_cutlist", &request)
        .unwrap_err()
        .contains("cannot open image"));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn vfx_is_deterministic_on_arbitrary_seek_and_compositor_renders_cutlist() {
    let dir = temp_test_dir("compositor");
    let plate = synthetic_parabola_plate(
        160,
        90,
        0.50,
        0.0,
        0.10,
        [0.22, 0.25, 0.30],
        [0.10, 0.11, 0.14],
    );
    let arc_fn = |_: f32| 45.0f32;
    let fx = ProceduralVfx::Sparks {
        seed: 7,
        wave_count: 2,
        origin_x: 0.5,
        origin_y: 0.5,
        intensity: 1.0,
    };
    let a = apply_vfx(&plate, &fx, 9, 24, &arc_fn);
    let b = apply_vfx(&plate, &fx, 9, 24, &arc_fn);
    assert_eq!(
        a.data, b.data,
        "VFX must be bitwise deterministic on arbitrary frame seek"
    );

    // Save plate & render 2-shot cutlist with curved title & contact sheet
    let plate_path = dir.join("plate.png");
    save_rgb_f32(&plate, &plate_path, 95).unwrap();

    let cutlist = CinemaCutList {
        contract_version: CUTLIST_CONTRACT_VERSION.to_string(),
        version: 1,
        fps: 24.0,
        width: 160,
        height: 90,
        anchor_mode: AnchorMode::ConvexArc,
        target_x: 0.5,
        target_y: 0.5,
        sag_target: 0.14,
        max_scale: 1.5,
        grade: GradeConfig::default(),
        title_overlay: Some(CurvedTitleSpec {
            text: "CHINA".to_string(),
            start_frame: 2,
            end_frame: 6,
            y_offset_px: -12.0,
            max_tilt_slope: 0.19,
            scale: 2,
            scale_end: None,
            color_rgb: [1.0, 0.98, 0.94],
            color_rgb_dark: None,
            shadow_alpha: 0.5,
            font_family: None,
            hard_cut_alpha: false,
        }),
        title_overlays: Vec::new(),
        credit_overlay: None,
        lower_thirds: Vec::new(),
        audio_path: None,
        narration_path: None,
        bgm_path: None,
        bgm_gain_db: -12.0,
        duck_bgm_db: -10.0,
        subtitle_path: None,
        burn_subtitles: false,
        shots: vec![
            CutShot {
                id: "s01".into(),
                modality: ShotModality::Still,
                plate_name: None,
                source_path: plate_path.to_string_lossy().into_owned(),
                frames: 4,
                source_start_frame: 0,
                zoom_rate: 0.002,
                zoom_start_scale: 1.0,
                push_ease: 0.0,
                dc_offset: 0.0,
                sag_target: None,
                max_scale: None,
                target_x: None,
                flip_x: false,
                chroma_scale: None,
                dy_offset_px: 0.0,
                title_ink: None,
                moving: false,
                is_locked_first_frame: false,
                transition: ShotTransition::Cut,
                transition_frames: 0,
                vfx: vec![],
                tags: vec!["still".into()],
                notes: None,
            },
            CutShot {
                id: "s02".into(),
                modality: ShotModality::ProceduralVfx,
                plate_name: None,
                source_path: plate_path.to_string_lossy().into_owned(),
                frames: 4,
                source_start_frame: 0,
                zoom_rate: 0.0,
                zoom_start_scale: 1.0,
                push_ease: 0.0,
                dc_offset: 0.0,
                sag_target: None,
                max_scale: None,
                target_x: None,
                flip_x: false,
                chroma_scale: None,
                dy_offset_px: 0.0,
                title_ink: None,
                moving: true,
                is_locked_first_frame: false,
                transition: ShotTransition::Cut,
                transition_frames: 0,
                vfx: vec![fx],
                tags: vec!["vfx".into()],
                notes: None,
            },
        ],
    };

    // Immutable cutlist snapshot + refusal on duplicate version + diff on v2
    let snap1 = save_versioned_cutlist(&dir, &cutlist, "initial rough cut").unwrap();
    assert_eq!(snap1["version"], 1);
    let overwrite_err = save_versioned_cutlist(&dir, &cutlist, "overwrite attempt").unwrap_err();
    assert_eq!(overwrite_err.kind(), std::io::ErrorKind::AlreadyExists);
    assert!(
        overwrite_err.to_string().contains("increment version to 2"),
        "{overwrite_err}"
    );

    let mut cutlist_v2 = cutlist.clone();
    cutlist_v2.version = 2;
    cutlist_v2.shots[1].frames = 6;
    let diff = diff_cutlists(&cutlist, &cutlist_v2);
    assert_eq!(diff["frame_delta"], 2);
    let snap2 = save_versioned_cutlist(&dir, &cutlist_v2, "extend shot 2").unwrap();
    assert_eq!(snap2["diff"]["frame_delta"], 2);

    let sheet_out = dir.join("cut_sheet.jpg");
    let (frames, receipt) =
        render_cutlist_frames(&cutlist, &BTreeMap::new(), &dir, None, Some(&sheet_out)).unwrap();
    assert_eq!(frames.len(), 8);
    assert!(sheet_out.is_file());
    assert_eq!(receipt["shots"], 2);

    // Curved title actually alters pixels during its active window
    let mut canvas = RgbF32::zeros(160, 90);
    overlay_curved_title(&mut canvas, cutlist.title_overlay.as_ref().unwrap(), &|x| {
        45.0 + 0.0005 * (x - 80.0).powi(2)
    });
    let bright_pixels = canvas.data.iter().filter(|&&v| v > 0.5).count();
    assert!(
        bright_pixels > 20,
        "curved title should paint visible glyphs"
    );

    // A/B comparison frames render cleanly
    let ab = compose_ab_comparison_frames(&frames, &frames, "V1", "V2", 160, 180);
    assert_eq!(ab.len(), 8);
    assert_eq!(ab[0].width, 160);
    assert_eq!(ab[0].height, 180);

    // Inspect image transform helper works
    let (png_bytes, meta) = transform_for_inspection(
        &plate_path,
        Some([0.1, 0.1, 0.8, 0.8]),
        Some(0.75),
        Some(0),
        true,
        Some(0.5),
    )
    .unwrap();
    assert!(png_bytes.starts_with(b"\x89PNG"));
    assert!(meta["output_width"].as_u64().unwrap() <= 128);

    std::fs::remove_dir_all(&dir).expect("cleanup temp dir");
}

#[test]
fn audio_stem_analysis_yin_pitch_and_score_render_work_pure_rust() {
    let dir = temp_test_dir("audio");
    let sr = 16000u32;

    // 1. Synthesize clean A4 (440 Hz) tone -> YIN note tracker detects A4 within ±2 Hz
    let n_tone = sr as usize;
    let mut tone = Vec::with_capacity(n_tone);
    for i in 0..n_tone {
        let t = i as f32 / sr as f32;
        tone.push(0.5 * (2.0 * PI * 440.0 * t).sin());
    }
    let tone_buf = AudioBuffer {
        sample_rate: sr,
        channels: 1,
        samples: tone,
    };
    let notes_report = analyze_audio_buffer(&tone_buf, AudioAnalyzeMode::Notes, None, 24.0, None);
    let notes = notes_report["notes"].as_array().unwrap();
    assert!(!notes.is_empty(), "expected YIN to detect held A4 note");
    assert_eq!(notes[0]["note"], "A4");
    assert!((notes[0]["median_hz"].as_f64().unwrap() - 440.0).abs() < 3.0);

    // 2. Synthesize percussive stem WAV with crisp hits at 0.25s and 0.75s
    let hit_frames = sr as usize;
    let mut stem_samples = vec![0.0f32; hit_frames * 2];
    for &hit_t in &[0.25f32, 0.75f32] {
        let start = (hit_t * sr as f32) as usize;
        for k in 0..(sr as usize / 6) {
            if start + k >= hit_frames {
                break;
            }
            let dt = k as f32 / sr as f32;
            let env = (-dt * 28.0).exp();
            let v = env * (2.0 * PI * 220.0 * dt).sin() * 0.85;
            stem_samples[(start + k) * 2] += v;
            stem_samples[(start + k) * 2 + 1] += v;
        }
    }
    let stem_buf = AudioBuffer {
        sample_rate: sr,
        channels: 2,
        samples: stem_samples,
    };
    let stem_path = dir.join("drum_stem.wav");
    write_wav_file(&stem_buf, &stem_path).unwrap();
    let roundtrip = read_wav_file(&stem_path).unwrap();
    assert_eq!(roundtrip.sample_rate, sr);
    assert_eq!(roundtrip.num_frames(), hit_frames);

    let strokes = analyze_audio_buffer(&roundtrip, AudioAnalyzeMode::Strokes, None, 24.0, None);
    assert!(
        strokes["stroke_count"].as_u64().unwrap() >= 2,
        "expected >=2 strokes, got {strokes}"
    );

    // 3. BPM ramp math + declarative multi-bus score render + cut sync verification
    let ramp = vec![
        BpmKeyframe {
            beat: 0.0,
            bpm: 120.0,
        },
        BpmKeyframe {
            beat: 4.0,
            bpm: 120.0,
        },
    ];
    assert!((beat_to_seconds(2.0, &ramp) - 1.0).abs() < 1e-4);

    let spec = ScoreSpec {
        contract_version: "motion-audio-v2".into(),
        sample_rate: sr,
        duration_s: 2.0,
        target_lufs: -14.0,
        true_peak_db: -1.0,
        soft_clip_drive: 1.2,
        reverb_decay_s: 0.35,
        bpm_ramp: ramp,
        buses: vec![
            BusSpec {
                name: "perc".into(),
                gain_db: 0.0,
                pan: 0.0,
                highpass_hz: Some(40.0),
                lowpass_hz: None,
                reverb_send: 0.25,
                duck_by_bus: None,
                duck_db: -10.0,
                duck_attack_s: 0.08,
                duck_release_s: 0.35,
            },
            BusSpec {
                name: "sub".into(),
                gain_db: -3.0,
                pan: 0.0,
                highpass_hz: None,
                lowpass_hz: Some(180.0),
                reverb_send: 0.0,
                duck_by_bus: None,
                duck_db: -10.0,
                duck_attack_s: 0.08,
                duck_release_s: 0.35,
            },
        ],
        events: vec![
            ScoreEvent::Slice {
                bus: "perc".into(),
                source_path: stem_path.to_string_lossy().into_owned(),
                at_s: Some(0.5),
                at_beat: None,
                src_start_s: 0.23,
                src_end_s: Some(0.45),
                align_attack: true,
                pitch_shift_semitones: 0.0,
                gain_db: 0.0,
                pan: 0.0,
                fade_in_s: 0.002,
                fade_out_s: 0.02,
            },
            ScoreEvent::SubDrop {
                bus: "sub".into(),
                at_s: Some(1.0),
                at_beat: None,
                duration_s: 0.6,
                start_hz: 96.0,
                end_hz: 36.0,
                gain_db: 0.0,
            },
        ],
        cut_timestamps_s: vec![0.5, 1.0],
        fps: 24.0,
        title_drop_s: Some(1.0),
    };

    let (master, stems, receipt) = render_score_buffer(&spec, &dir, None).unwrap();
    assert_eq!(stems.len(), 2);
    let max_peak = master
        .samples
        .iter()
        .map(|x| x.abs())
        .fold(0.0f32, f32::max);
    assert!(
        max_peak > 0.05 && max_peak <= 1.0,
        "unexpected master peak {max_peak}"
    );
    assert!(
        receipt["cuts_verification"]["within_one_frame_rate"]
            .as_f64()
            .unwrap()
            >= 0.5
    );

    std::fs::remove_dir_all(&dir).expect("cleanup temp dir");
}

#[test]
fn budget_quote_approval_token_and_ledger_gate_enforce_caps() {
    let dir = temp_test_dir("budget");
    let req = CostQuoteRequest {
        items: vec![
            CostQuoteItem {
                kind: MediaSpendKind::Image,
                creator_id: "openai".into(),
                model_id: "gpt-image-2".into(),
                tier: Some("medium".into()),
                count: 4,
                duration_s: None,
                explicit_unit_price_usd: None,
            },
            CostQuoteItem {
                kind: MediaSpendKind::Audio,
                creator_id: "google".into(),
                model_id: "lyria-3-clip-preview".into(),
                tier: None,
                count: 2,
                duration_s: None,
                explicit_unit_price_usd: None,
            },
        ],
        retry_multiplier: 1.5,
        budget_cap_usd: Some(2.0),
        cny_per_usd: None,
        project_dir: Some(dir.to_string_lossy().into_owned()),
    };

    let quote = build_cost_quote(&req).unwrap();
    assert_eq!(quote["pricing_known"], true);
    assert!(quote["base_total_usd"].as_f64().unwrap() > 0.2);
    assert_eq!(quote["exceeds_budget_cap"], false);
    let qhash = quote["quote_hash"].as_str().unwrap();

    let token = issue_approval_token(qhash, "user:1", 0.50);
    assert_eq!(verify_approval_token(&token, qhash, 0.35), Ok(()));
    let over_cap = verify_approval_token(&token, qhash, 0.75).unwrap_err();
    assert_eq!(
        over_cap,
        "estimated spend $0.7500 exceeds approved cap $0.5000"
    );
    let wrong_hash = verify_approval_token(&token, "wrong-hash", 0.10).unwrap_err();
    assert!(
        wrong_hash.starts_with("approval token quote_hash mismatch (expected wrong-hash, got "),
        "{wrong_hash}"
    );
    let mut tampered = token.clone();
    tampered.max_usd = 50.0;
    assert_eq!(
        verify_approval_token(&tampered, qhash, 0.10),
        Err("approval token signature verification failed".to_string())
    );
    let mut no_approver = token.clone();
    no_approver.approved_by = "   ".to_string();
    assert_eq!(
        verify_approval_token(&no_approver, qhash, 0.10),
        Err("approval token missing approved_by identity".to_string())
    );

    // Durable approval persistence round-trip
    let approval_path = save_approval_record(&dir, &token).unwrap();
    assert!(approval_path.is_file());
    let loaded = load_approval_record(&dir, qhash).unwrap().unwrap();
    assert_eq!(loaded.signature, token.signature);
    assert_eq!(loaded.approved_by, "user:1");
    assert_eq!(list_approval_records(&dir).unwrap().len(), 1);
    assert!(load_approval_record(&dir, "nonexistent").unwrap().is_none());

    let entry1 = LedgerEntry {
        timestamp_ms: 1,
        owner_id: "owner-1".into(),
        quote_hash: qhash.into(),
        kind: MediaSpendKind::Image,
        creator_id: "openai".into(),
        model_id: "gpt-image-2".into(),
        units: 4.0,
        cost_usd: 0.20,
        provider_request_id: Some("req-1".into()),
    };
    record_spend_and_check_budget(&dir, &entry1, Some(0.30)).unwrap();
    let (spent, cnt) = read_ledger_total_usd(&dir).unwrap();
    assert!((spent - 0.20).abs() < 1e-6 && cnt == 1);

    // Second spend pushes cumulative to 0.40 > 0.30 cap -> MUST be refused!
    let err = record_spend_and_check_budget(&dir, &entry1, Some(0.30)).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);

    // Unknown model pricing never invents a price
    let unknown_quote = build_cost_quote(&CostQuoteRequest {
        items: vec![CostQuoteItem {
            kind: MediaSpendKind::Video,
            creator_id: "volcengine".into(),
            model_id: "doubao-seedance-2-0-pro".into(),
            tier: None,
            count: 3,
            duration_s: Some(5.0),
            explicit_unit_price_usd: None,
        }],
        retry_multiplier: 1.5,
        budget_cap_usd: None,
        cny_per_usd: None,
        project_dir: None,
    })
    .unwrap();
    assert_eq!(unknown_quote["pricing_known"], false);

    // Taste rating summarizer & unified dispatcher smoke check
    let ratings = vec![
        CandidateRating {
            candidate_id: "c1".into(),
            shot_id: Some("s1".into()),
            modality: Some("video".into()),
            moving: Some(true),
            score: Some(5),
            verdict: Some("like".into()),
            tags: vec!["clean_sky".into(), "high_contrast".into()],
            comment: None,
        },
        CandidateRating {
            candidate_id: "c2".into(),
            shot_id: Some("s2".into()),
            modality: Some("still".into()),
            moving: Some(false),
            score: Some(1),
            verdict: Some("reject".into()),
            tags: vec!["cluttered".into()],
            comment: None,
        },
    ];
    let taste = summarize_taste_ratings(&ratings, None).unwrap();
    assert_eq!(taste["liked"], 1);
    assert_eq!(taste["rejected"], 1);
    assert!(taste["moving_like_rate"].as_f64().unwrap() > 0.9);

    let dispatched =
        dispatch_cinema_op("cinema_taste_summary", &json!({ "ratings": ratings })).unwrap();
    assert_eq!(dispatched["ok"], true);

    std::fs::remove_dir_all(&dir).expect("cleanup temp dir");
}

#[test]
fn cutlist_validation_and_diff_catch_structural_violations_and_summarize_edits() {
    use super::cutlist::validate_cutlist;

    let bad = CinemaCutList {
        contract_version: "wrong-v0".into(),
        version: 0,
        fps: 240.0,
        width: 1921,
        height: 1080,
        anchor_mode: AnchorMode::ConvexArc,
        target_x: 0.5,
        target_y: 0.5,
        sag_target: 0.14,
        max_scale: 1.5,
        grade: GradeConfig::default(),
        title_overlay: None,
        title_overlays: Vec::new(),
        credit_overlay: None,
        lower_thirds: Vec::new(),
        audio_path: None,
        narration_path: None,
        bgm_path: None,
        bgm_gain_db: -12.0,
        duck_bgm_db: -10.0,
        subtitle_path: None,
        burn_subtitles: false,
        shots: vec![
            CutShot {
                id: "s1".into(),
                modality: ShotModality::Still,
                plate_name: None,
                source_path: "".into(),
                frames: 0,
                source_start_frame: 0,
                zoom_rate: 0.0,
                zoom_start_scale: 1.0,
                push_ease: 0.0,
                dc_offset: 0.0,
                sag_target: None,
                max_scale: None,
                target_x: None,
                flip_x: false,
                chroma_scale: None,
                dy_offset_px: 0.0,
                title_ink: None,
                moving: false,
                is_locked_first_frame: false,
                transition: ShotTransition::Cut,
                transition_frames: 0,
                vfx: vec![],
                tags: vec![],
                notes: None,
            },
            CutShot {
                id: "s1".into(),
                modality: ShotModality::Video,
                plate_name: None,
                source_path: "clip.mp4".into(),
                frames: 24,
                source_start_frame: 0,
                zoom_rate: 0.0,
                zoom_start_scale: 1.0,
                push_ease: 0.0,
                dc_offset: 0.0,
                sag_target: None,
                max_scale: None,
                target_x: None,
                flip_x: false,
                chroma_scale: None,
                dy_offset_px: 0.0,
                title_ink: None,
                moving: true,
                is_locked_first_frame: false,
                transition: ShotTransition::Cut,
                transition_frames: 0,
                vfx: vec![],
                tags: vec![],
                notes: None,
            },
        ],
    };
    let findings = validate_cutlist(&bad).join("\n");
    for expected in [
        "unsupported contract_version 'wrong-v0'",
        "cutlist version must be >= 1",
        "must be positive even integers",
        "fps 240 must be in [1.0, 120.0]",
        "duplicate shot id 's1'",
        "shot 's1' has frames == 0",
        "shot 's1' has empty source_path",
    ] {
        assert!(
            findings.contains(expected),
            "missing `{expected}` in:\n{findings}"
        );
    }

    let mk_shot = |id: &str, frames: usize, modality: ShotModality| CutShot {
        id: id.into(),
        modality,
        plate_name: None,
        source_path: format!("{id}.png"),
        frames,
        source_start_frame: 0,
        zoom_rate: 0.0,
        zoom_start_scale: 1.0,
        push_ease: 0.0,
        dc_offset: 0.0,
        sag_target: None,
        max_scale: None,
        target_x: None,
        flip_x: false,
        chroma_scale: None,
        dy_offset_px: 0.0,
        title_ink: None,
        moving: false,
        is_locked_first_frame: false,
        transition: ShotTransition::Cut,
        transition_frames: 0,
        vfx: vec![],
        tags: vec![],
        notes: None,
    };
    let base = CinemaCutList {
        contract_version: CUTLIST_CONTRACT_VERSION.into(),
        version: 1,
        fps: 24.0,
        width: 1920,
        height: 1080,
        anchor_mode: AnchorMode::ConvexArc,
        target_x: 0.5,
        target_y: 0.5,
        sag_target: 0.14,
        max_scale: 1.5,
        grade: GradeConfig::default(),
        title_overlay: None,
        title_overlays: Vec::new(),
        credit_overlay: None,
        lower_thirds: Vec::new(),
        audio_path: None,
        narration_path: None,
        bgm_path: None,
        bgm_gain_db: -12.0,
        duck_bgm_db: -10.0,
        subtitle_path: None,
        burn_subtitles: false,
        shots: vec![
            mk_shot("a", 24, ShotModality::Still),
            mk_shot("b", 48, ShotModality::Still),
        ],
    };
    assert!(validate_cutlist(&base).is_empty());
    let mut next = base.clone();
    next.version = 2;
    next.shots = vec![
        mk_shot("b", 36, ShotModality::Video),
        mk_shot("c", 24, ShotModality::Frames),
    ];
    let diff = diff_cutlists(&base, &next);
    assert_eq!(diff["added"], json!(["c"]));
    assert_eq!(diff["removed"], json!(["a"]));
    assert_eq!(diff["frame_delta"], json!(-12));
    let b_changes = diff["modified"][0]["changes"].as_array().unwrap();
    assert!(b_changes.iter().any(|c| c == "order:1->0"), "{b_changes:?}");
    assert!(
        b_changes.iter().any(|c| c == "frames:48->36"),
        "{b_changes:?}"
    );
    assert!(
        b_changes.iter().any(|c| c == "modality:Still->Video"),
        "{b_changes:?}"
    );
}

#[test]
fn optical_flow_warping_clamps_boundaries_and_consistency_measures_cancellation() {
    use super::flow::{compute_dense_flow, forward_backward_error, warp_rgb_by_flow, FlowField};
    use super::image_ops::GrayF32;

    // Tiny or mismatched inputs fail safely to zero flow field without panicking.
    let small = GrayF32::zeros(4, 4);
    let f_small = compute_dense_flow(&small, &small);
    assert!(f_small.u.iter().all(|&v| v == 0.0) && f_small.v.iter().all(|&v| v == 0.0));

    // Known pixel grid warped with alpha=0 (identity), alpha=1 (shift by +2px in x), and extreme out-of-bounds flow.
    let mut src = RgbF32::zeros(16, 12);
    for y in 0..12 {
        for x in 0..16 {
            src.set(x, y, [x as f32 / 15.0, y as f32 / 11.0, 0.5]);
        }
    }
    let mut flow = FlowField::zeros(16, 12);
    for y in 0..12 {
        for x in 0..16 {
            flow.set(x, y, 2.0, 0.0);
        }
    }
    let id = warp_rgb_by_flow(&src, &flow, 0.0);
    assert_eq!(id.get(7, 5), src.get(7, 5));

    let shifted = warp_rgb_by_flow(&src, &flow, 1.0);
    // dst(7, 5) = src(7 - 2, 5) = src(5, 5).
    assert!((shifted.get(7, 5)[0] - src.get(5, 5)[0]).abs() < 1e-5);

    // Extreme flow reflects cleanly at boundaries and produces finite pixels in [0, 1].
    let mut huge = FlowField::zeros(16, 12);
    for y in 0..12 {
        for x in 0..16 {
            huge.set(x, y, 500.0, -500.0);
        }
    }
    let warped_huge = warp_rgb_by_flow(&src, &huge, 1.0);
    assert!(warped_huge
        .data
        .iter()
        .all(|v| v.is_finite() && (0.0..=1.0).contains(v)));

    // Exact inverse flow gives zero forward-backward error; identical forward flows give 2*|u|.
    let mut rev = FlowField::zeros(16, 12);
    for y in 0..12 {
        for x in 0..16 {
            rev.set(x, y, -2.0, 0.0);
        }
    }
    let zero_err = forward_backward_error(&flow, &rev);
    assert!(zero_err.data.iter().all(|&e| e < 1e-5));
    let double_err = forward_backward_error(&flow, &flow);
    assert!((double_err.get(6, 6) - 4.0).abs() < 1e-5);
}

#[test]
fn narration_shot_lengths_follow_the_stitched_sample_clock() {
    let dir = temp_test_dir("narration-clock");
    let clip = dir.join("clip.wav");
    // 200.5 ms of speech and a 50 ms pause per shot, including the last pause.
    write_wav_file(
        &AudioBuffer {
            sample_rate: 48_000,
            channels: 1,
            samples: vec![0.25; 9_624],
        },
        &clip,
    )
    .unwrap();
    let segments: Vec<_> = (1..=20)
        .map(|i| NarrationSegmentInput {
            id: i.to_string(),
            text: format!("Line {i}"),
            audio_path: clip.clone(),
            pause_after_s: 0.05,
        })
        .collect();
    let wav = dir.join("speech.wav");
    let srt = dir.join("speech.srt");
    let vtt = dir.join("speech.vtt");
    let receipt = stitch_narration_segments(&segments, &wav, Some(&srt), Some(&vtt), None).unwrap();
    let frames = read_wav_file(&wav).unwrap().num_frames();
    assert_eq!(frames, 20 * 12_024);
    assert_eq!(receipt["total_duration_s"], 5.01);
    let cues = receipt["timeline_cues"].as_array().unwrap();
    assert_eq!(cues.len(), segments.len());
    let (srt, _) = crate::motion::srt::parse_srt(&std::fs::read_to_string(srt).unwrap());
    let (vtt, _) = crate::motion::srt::parse_srt(&std::fs::read_to_string(vtt).unwrap());
    assert_eq!(srt.len(), segments.len());
    assert_eq!(vtt.len(), segments.len());
    assert_eq!(srt[0].end, 0.201);
    assert_eq!(srt[1].start, 0.251);
    for ((s, v), cue) in srt.iter().zip(&vtt).zip(cues) {
        assert_eq!((s.start, s.end), (v.start, v.end));
        assert_eq!(cue["start_s"], s.start);
        assert_eq!(cue["end_s"], s.end);
    }
    for fps in [24, 30] {
        let key = format!("recommended_frames_{fps}fps");
        let total = format!("recommended_total_frames_{fps}fps");
        let mut cursor = 0;
        for (i, cue) in cues.iter().enumerate() {
            cursor += cue[&key].as_u64().unwrap() as usize;
            assert_eq!(cursor, ((i + 1) * 12_024 * fps).div_ceil(48_000));
        }
        assert_eq!(cursor, (frames * fps).div_ceil(48_000));
        assert_eq!(receipt[total], cursor);
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn narrated_deck_cuts_distinguish_one_sample_at_ntsc_rate() {
    use super::compositor::FrameRate;
    use super::score::stitch_narration_track;

    let dir = temp_test_dir("narration-ntsc");
    let clip = dir.join("clip.wav");
    // At 30000/1001 fps exactly five video frames span 8008 PCM frames.
    write_wav_file(&AudioBuffer::new(48_000, 2, 8_008), &clip).unwrap();
    let segments = [0, 1].map(|i| NarrationSegmentInput {
        id: i.to_string(),
        text: format!("Line {i}"),
        audio_path: clip.clone(),
        pause_after_s: i as f64 / 48_000.0,
    });
    let track =
        stitch_narration_track(&segments, &dir.join("speech.wav"), None, None, None).unwrap();
    let rate = FrameRate::from_fps(30_000.0 / 1001.0);
    assert_eq!(track.cues[0].shot_frames(rate, 0), 5);
    assert_eq!(track.cues[1].shot_frames(rate, 5), 6);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn subframe_narration_keeps_one_frame_per_shot_in_the_total() {
    let dir = temp_test_dir("narration-short");
    let clip = dir.join("clip.wav");
    write_wav_file(&AudioBuffer::new(48_000, 1, 480), &clip).unwrap();
    let segments = ["a", "b"].map(|id| NarrationSegmentInput {
        id: id.into(),
        text: id.into(),
        audio_path: clip.clone(),
        pause_after_s: 0.0,
    });
    let receipt =
        stitch_narration_segments(&segments, &dir.join("speech.wav"), None, None, None).unwrap();
    assert_eq!(receipt["ok"], false, "silent audio must still fail QA");
    assert_eq!(receipt["recommended_total_frames_24fps"], 2);
    assert_eq!(receipt["recommended_total_frames_30fps"], 2);
    for cue in receipt["timeline_cues"].as_array().unwrap() {
        assert_eq!(cue["recommended_frames_24fps"], 1);
        assert_eq!(cue["recommended_frames_30fps"], 1);
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn voiceover_sidechain_ducking_narration_stitch_and_transitions_work_pure_rust() {
    let dir = temp_test_dir("av-studio");
    let sr = 16000u32;

    // 1. Synthesize two narration segments (0.6s and 0.8s) + steady BGM tone (2.5s)
    let make_sine_wav = |path: &std::path::Path, dur_s: f32, freq_hz: f32, amp: f32| {
        let frames = (dur_s * sr as f32).round() as usize;
        let mut samples = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            let t = i as f32 / sr as f32;
            let v = amp * (2.0 * PI * freq_hz * t).sin();
            samples.push(v);
            samples.push(v);
        }
        write_wav_file(
            &AudioBuffer {
                sample_rate: sr,
                channels: 2,
                samples,
            },
            path,
        )
        .unwrap();
    };

    let seg1_path = dir.join("seg1.wav");
    let seg2_path = dir.join("seg2.wav");
    let bgm_path = dir.join("bgm.wav");
    make_sine_wav(&seg1_path, 0.6, 320.0, 0.55);
    make_sine_wav(&seg2_path, 0.8, 360.0, 0.55);
    make_sine_wav(&bgm_path, 2.5, 180.0, 0.45);

    // 2. Stitch narration segments -> 48kHz stereo WAV + aligned SRT + WebVTT
    let narr_wav = dir.join("narration.wav");
    let srt_path = dir.join("narration.srt");
    let vtt_path = dir.join("narration.vtt");
    let stitch = stitch_narration_segments(
        &[
            NarrationSegmentInput {
                id: "s01".into(),
                text: "第一幕：开启产品新纪元。".into(),
                audio_path: seg1_path.clone(),
                pause_after_s: 0.4,
            },
            NarrationSegmentInput {
                id: "s02".into(),
                text: "第二幕：数据驱动高增长。".into(),
                audio_path: seg2_path.clone(),
                pause_after_s: 0.2,
            },
        ],
        &narr_wav,
        Some(&srt_path),
        Some(&vtt_path),
        None,
    )
    .unwrap();
    assert_eq!(stitch["ok"], true);
    assert_eq!(stitch["segment_count"], 2);
    assert!((stitch["total_duration_s"].as_f64().unwrap() - 2.0).abs() < 0.05);
    assert_eq!(stitch["recommended_total_frames_24fps"], 48);
    assert_eq!(stitch["recommended_total_frames_30fps"], 60);
    let cues = stitch["timeline_cues"].as_array().unwrap();
    assert_eq!(cues[0]["id"], "s01");
    assert!((cues[1]["start_s"].as_f64().unwrap() - 1.0).abs() < 0.03);
    assert!(narr_wav.is_file() && srt_path.is_file() && vtt_path.is_file());
    let srt_text = std::fs::read_to_string(&srt_path).unwrap();
    let vtt_text = std::fs::read_to_string(&vtt_path).unwrap();
    assert!(vtt_text.starts_with("WEBVTT"));
    assert!(vtt_text.contains("第一幕：开启产品新纪元。"));
    let converted_vtt = srt_to_vtt(&srt_text);
    assert!(converted_vtt.contains("00:00:01.000 -->"));

    // 3. Sidechain ducking: voice active during [0.8s, 1.4s], silent during [0.0s, 0.6s].
    // Verify BGM stem RMS drops measurably (> 6 dB) while voice is speaking.
    let duck_spec = ScoreSpec {
        contract_version: "motion-audio-v2".into(),
        sample_rate: sr,
        duration_s: 2.2,
        target_lufs: -14.0,
        true_peak_db: -1.0,
        soft_clip_drive: 1.05,
        reverb_decay_s: 0.0,
        bpm_ramp: vec![],
        buses: vec![
            BusSpec {
                name: "voice".into(),
                gain_db: 0.0,
                pan: 0.0,
                highpass_hz: None,
                lowpass_hz: None,
                reverb_send: 0.0,
                duck_by_bus: None,
                duck_db: 0.0,
                duck_attack_s: 0.05,
                duck_release_s: 0.25,
            },
            BusSpec {
                name: "bgm".into(),
                gain_db: -6.0,
                pan: 0.0,
                highpass_hz: None,
                lowpass_hz: None,
                reverb_send: 0.0,
                duck_by_bus: Some("voice".into()),
                duck_db: -12.0,
                duck_attack_s: 0.04,
                duck_release_s: 0.25,
            },
        ],
        events: vec![
            ScoreEvent::Voiceover {
                bus: "voice".into(),
                source_path: seg1_path.to_string_lossy().into_owned(),
                at_s: 0.8,
                gain_db: 0.0,
                fade_s: 0.01,
            },
            ScoreEvent::LoopBed {
                bus: "bgm".into(),
                source_path: bgm_path.to_string_lossy().into_owned(),
                start_s: 0.0,
                end_s: 2.2,
                src_start_s: 0.0,
                src_end_s: None,
                crossfade_s: 0.1,
                gain_db: 0.0,
            },
        ],
        cut_timestamps_s: vec![],
        fps: 24.0,
        title_drop_s: None,
    };
    let (_master, stems, receipt) = render_score_buffer(&duck_spec, &dir, None).unwrap();
    let bgm_stem = stems.get("bgm").expect("bgm stem rendered").to_mono();
    let rms_window = |t0: f64, t1: f64| -> f64 {
        let i0 = (t0 * sr as f64) as usize;
        let i1 = ((t1 * sr as f64) as usize).min(bgm_stem.len());
        let sum: f64 = bgm_stem[i0..i1]
            .iter()
            .map(|&s| (s as f64) * (s as f64))
            .sum();
        (sum / (i1 - i0).max(1) as f64).sqrt()
    };
    let rms_idle = rms_window(0.1, 0.5);
    let rms_ducked = rms_window(0.95, 1.3);
    let attenuation_db = 20.0 * (rms_ducked / rms_idle.max(1e-9)).log10();
    assert!(
        attenuation_db < -8.0,
        "expected BGM to duck by >8 dB under voiceover, got {attenuation_db:.2} dB (idle={rms_idle:.4}, ducked={rms_ducked:.4})"
    );
    assert_eq!(receipt["audio_qa"]["ok"], true);
    assert_eq!(
        receipt["audio_qa"]["ducked_buses"],
        json!(["bgm<-voice(-12.0dB)"])
    );

    // 4. High-level mix_narration_with_bgm helper produces playable 48kHz master WAV
    let mixed_wav = dir.join("mixed.wav");
    let mix_receipt = mix_narration_with_bgm(
        Some(&narr_wav),
        Some(&bgm_path),
        2.0,
        -12.0,
        -10.0,
        &mixed_wav,
        &dir,
        None,
    )
    .unwrap();
    assert!(mixed_wav.is_file());
    assert_eq!(mix_receipt["audio_qa"]["ok"], true);

    // 5. Speech budget quoting works cleanly with MediaSpendKind::Speech
    let speech_quote = build_cost_quote(&CostQuoteRequest {
        items: vec![CostQuoteItem {
            kind: MediaSpendKind::Speech,
            creator_id: "openai".into(),
            model_id: "gpt-4o-mini-tts".into(),
            tier: None,
            count: 3,
            duration_s: Some(30.0),
            explicit_unit_price_usd: Some(0.015),
        }],
        retry_multiplier: 1.0,
        budget_cap_usd: Some(1.0),
        cny_per_usd: None,
        project_dir: None,
    })
    .unwrap();
    assert_eq!(speech_quote["pricing_known"], true);
    assert!((speech_quote["base_total_usd"].as_f64().unwrap() - 0.045).abs() < 1e-6);

    // 6. Crossfade & FadeBlack transitions blend frames deterministically
    let bright_plate = synthetic_parabola_plate(
        80,
        46,
        0.5,
        0.0,
        0.0,
        [0.90, 0.90, 0.90],
        [0.90, 0.90, 0.90],
    );
    let dark_plate = synthetic_parabola_plate(
        80,
        46,
        0.5,
        0.0,
        0.0,
        [0.10, 0.10, 0.10],
        [0.10, 0.10, 0.10],
    );
    let bright_path = dir.join("bright.png");
    let dark_path = dir.join("dark.png");
    save_rgb_f32(&bright_plate, &bright_path, 95).unwrap();
    save_rgb_f32(&dark_plate, &dark_path, 95).unwrap();

    let trans_cutlist = CinemaCutList {
        contract_version: CUTLIST_CONTRACT_VERSION.to_string(),
        version: 1,
        fps: 24.0,
        width: 80,
        height: 46,
        anchor_mode: AnchorMode::default(),
        target_x: 0.5,
        target_y: 0.5,
        sag_target: 0.0,
        max_scale: 1.0,
        grade: GradeConfig {
            enabled: false,
            soften: false,
            chroma_scale: 1.0,
        },
        title_overlay: None,
        title_overlays: Vec::new(),
        credit_overlay: None,
        lower_thirds: Vec::new(),
        audio_path: None,
        narration_path: None,
        bgm_path: None,
        bgm_gain_db: -12.0,
        duck_bgm_db: -10.0,
        subtitle_path: None,
        burn_subtitles: false,
        shots: vec![
            CutShot {
                id: "t1".into(),
                modality: ShotModality::Still,
                plate_name: None,
                source_path: bright_path.to_string_lossy().into_owned(),
                frames: 6,
                source_start_frame: 0,
                zoom_rate: 0.0,
                zoom_start_scale: 1.0,
                push_ease: 0.0,
                dc_offset: 0.0,
                sag_target: None,
                max_scale: None,
                target_x: None,
                flip_x: false,
                chroma_scale: None,
                dy_offset_px: 0.0,
                title_ink: None,
                moving: false,
                is_locked_first_frame: false,
                transition: ShotTransition::Cut,
                transition_frames: 0,
                vfx: vec![],
                tags: vec![],
                notes: None,
            },
            CutShot {
                id: "t2".into(),
                modality: ShotModality::Still,
                plate_name: None,
                source_path: dark_path.to_string_lossy().into_owned(),
                frames: 6,
                source_start_frame: 0,
                zoom_rate: 0.0,
                zoom_start_scale: 1.0,
                push_ease: 0.0,
                dc_offset: 0.0,
                sag_target: None,
                max_scale: None,
                target_x: None,
                flip_x: false,
                chroma_scale: None,
                dy_offset_px: 0.0,
                title_ink: None,
                moving: false,
                is_locked_first_frame: false,
                transition: ShotTransition::Crossfade,
                transition_frames: 4,
                vfx: vec![],
                tags: vec![],
                notes: None,
            },
            CutShot {
                id: "t3".into(),
                modality: ShotModality::Still,
                plate_name: None,
                source_path: bright_path.to_string_lossy().into_owned(),
                frames: 6,
                source_start_frame: 0,
                zoom_rate: 0.0,
                zoom_start_scale: 1.0,
                push_ease: 0.0,
                dc_offset: 0.0,
                sag_target: None,
                max_scale: None,
                target_x: None,
                flip_x: false,
                chroma_scale: None,
                dy_offset_px: 0.0,
                title_ink: None,
                moving: false,
                is_locked_first_frame: false,
                transition: ShotTransition::FadeBlack,
                transition_frames: 4,
                vfx: vec![],
                tags: vec![],
                notes: None,
            },
        ],
    };
    let (frames, _) =
        render_cutlist_frames(&trans_cutlist, &BTreeMap::new(), &dir, None, None).unwrap();
    assert_eq!(frames.len(), 18);
    let mid_crossfade_luma = frames[7].get(40, 23)[0];
    assert!(
        mid_crossfade_luma > 0.30 && mid_crossfade_luma < 0.70,
        "expected crossfade intermediate luminance, got {mid_crossfade_luma}"
    );
    let mid_fade_black_luma = frames[13].get(40, 23)[0];
    assert!(
        mid_fade_black_luma < 0.15,
        "expected dip-to-black near midpoint of FadeBlack transition, got {mid_fade_black_luma}"
    );

    std::fs::remove_dir_all(&dir).expect("cleanup temp dir");
}

#[test]
fn cjk_vector_typography_k_weighted_lufs_and_ambient_bgm_work() {
    use super::cutlist::LowerThirdSpec;
    use super::narrated_deck::{
        estimate_spoken_duration_s, inspect_video_subtitles, update_video_subtitles,
    };
    use super::score::{measure_k_weighted_lufs, synthesize_ambient_bgm_wav};
    use super::typography::{
        build_curved_title_html, build_lower_third_html, build_subtitle_cue_html,
        find_headless_chromium, rasterize_html_batch_with_chromium, RgbaLayer,
    };

    let dir = temp_test_dir("cjk_typo");
    let lt = LowerThirdSpec {
        title: "02 · 核心指标对比 (Q4 2026)".into(),
        subtitle: Some("Host · 实时数据验证".into()),
        start_frame: 0,
        end_frame: 24,
        accent_hex: Some("#F59E0B".into()),
    };
    let lt_html = build_lower_third_html(640, 360, &lt);
    assert!(lt_html.contains("核心指标对比"));
    assert!(lt_html.contains("Noto Sans CJK SC"));

    let sub_html = build_subtitle_cue_html(
        640,
        360,
        "欢迎来到 ToFu 2.0 发布会，本页展示原生可编辑图表与自动闪避配音。",
    );
    assert!(sub_html.replace("<br/>", "").contains("原生可编辑图表"));

    let arc_html = build_curved_title_html(
        1280,
        720,
        &CurvedTitleSpec {
            text: "山河万里 · China 2026".into(),
            start_frame: 0,
            end_frame: 24,
            y_offset_px: -20.0,
            max_tilt_slope: 0.19,
            scale: 6,
            scale_end: None,
            color_rgb: [1.0, 0.98, 0.94],
            color_rgb_dark: None,
            shadow_alpha: 0.55,
            font_family: None,
            hard_cut_alpha: false,
        },
        &|_x| 340.0,
    );
    assert!(arc_html.contains("<textPath"));
    assert!(arc_html.contains("山河万里"));

    if let Some(chrome) = find_headless_chromium() {
        let pngs = rasterize_html_batch_with_chromium(
            &chrome,
            &[(lt_html, 640, 360, true), (sub_html, 640, 360, true)],
        )
        .expect("chromium vector overlay batch");
        assert_eq!(pngs.len(), 2);
        let lt_layer = RgbaLayer::from_png_bytes(&pngs[0]).expect("decode lt rgba");
        let sub_layer = RgbaLayer::from_png_bytes(&pngs[1]).expect("decode sub rgba");
        assert_eq!(
            lt_layer.data[3], 0,
            "lower-third top-left must be transparent"
        );
        assert!(
            lt_layer.data.iter().skip(3).step_by(4).any(|&a| a > 180),
            "lower-third must have opaque rendered glyphs"
        );
        assert!(
            sub_layer.data.iter().skip(3).step_by(4).any(|&a| a > 180),
            "subtitle overlay must have opaque rendered CJK glyphs"
        );
        let mut frame = RgbF32::zeros(640, 360);
        lt_layer.composite_onto(&mut frame, 1.0);
        sub_layer.composite_onto(&mut frame, 1.0);
        assert!(
            frame.data.iter().any(|&v| v > 0.5),
            "composited frame must show bright typography"
        );
    }

    let d_zh = estimate_spoken_duration_s(
        "大家好，今天我们用十秒钟演示可编辑幻灯片一键生成带字幕配音视频。",
        None,
    );
    assert!((5.0..=15.0).contains(&d_zh), "d_zh={d_zh}");

    let bgm_wav = dir.join("ambient.wav");
    let bgm = synthesize_ambient_bgm_wav("ambient_tech", 3.0, &bgm_wav).expect("ambient bgm");
    assert!(bgm_wav.is_file());
    let lufs = measure_k_weighted_lufs(&bgm.samples, bgm.sample_rate);
    assert!(
        lufs > -45.0 && lufs < -5.0,
        "expected audible LUFS, got {lufs}"
    );

    let fake_mp4 = dir.join("demo.mp4");
    std::fs::write(&fake_mp4, b"ftyp").unwrap();
    let updated = update_video_subtitles(
        &fake_mp4,
        &[
            json!({"id": "slide-01", "page": 1, "start_s": 0.0, "end_s": 3.2, "text": "第一页中英混排字幕 Demo"}),
            json!({"id": "slide-02", "page": 2, "start_s": 3.6, "end_s": 6.8, "text": "第二页：图表与表格校验通过"}),
        ],
        false,
        None,
        None,
        None,
        None,
    )
    .expect("update subtitles");
    assert_eq!(updated["ok"], true);
    let inspected = inspect_video_subtitles(&fake_mp4).expect("inspect subtitles");
    assert_eq!(inspected["cues"].as_array().unwrap().len(), 2);
    assert_eq!(inspected["cues"][0]["text"], "第一页中英混排字幕 Demo");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn narrated_deck_bilingual_e2e_caching_and_subtitles_roundtrip() {
    use super::narrated_deck::{
        inspect_video_subtitles, render_narrated_deck, update_video_subtitles, NarratedDeckRequest,
    };
    use super::resolve_binary;
    use super::typography::{find_headless_chromium, rasterize_html_batch_with_chromium};
    use crate::slides::deck_composer;
    use std::path::PathBuf;

    let Some(chrome) = find_headless_chromium() else {
        return;
    };
    let Some(ffmpeg) = resolve_binary(None, "TOFU_FFMPEG_PATH", "ffmpeg") else {
        return;
    };
    let ffprobe = resolve_binary(None, "TOFU_FFPROBE_PATH", "ffprobe");

    let audit_env = std::env::var("TOFU_E2E_AUDIT_DIR").ok();
    let keep_artifacts = audit_env.as_ref().is_some_and(|s| !s.trim().is_empty());
    let dir = if let Some(ref custom) = audit_env.as_deref().filter(|s| !s.trim().is_empty()) {
        let p = PathBuf::from(custom);
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).expect("create audit dir");
        p
    } else {
        temp_test_dir("narrated_e2e")
    };

    let out_pptx = dir.join("bilingual_deck.pptx");
    let deck_payload = json!({
        "out_path": out_pptx.to_string_lossy(),
        "title": "ToFu Studio 2.0 · 智能交付引擎",
        "theme_preset": "midnight_tech",
        "slides": [
            {
                "layout": "cover",
                "kicker": "TOFU STUDIO 2.0 · RELEASE BRIEF",
                "title": "可编辑 PPT 与配音视频引擎",
                "subtitle": "Editable OOXML Decks · Broadcast Narrated MP4 · Zero-Drift Sync",
                "meta": "ToFu Engineering · 2026 Q4",
                "notes": "[Host]: 欢迎来到 ToFu 2.0，一键生成原生可编辑演示稿与广播级配音视频。"
            },
            {
                "layout": "kpi_grid",
                "title": "核心效能指标 · Production KPIs",
                "metrics": [
                    {"value": "3.4×", "label": "导出提速 Faster Export", "support": "纯 Rust 确定性 OOXML 编译"},
                    {"value": "100%", "label": "原生可编辑 Editable", "support": "文本/图表/表格全量可改"},
                    {"value": "-14 LUFS", "label": "广播响度 Broadcast Mix", "support": "人声触发 BGM 自动闪避"}
                ],
                "notes": "[Analyst]: 导出提速三点四倍，所有文本、图表与表格均支持 PowerPoint 原生编辑。"
            },
            {
                "layout": "chart_insight",
                "title": "阶段耗时对比 · Latency Breakdown",
                "chart": {
                    "chartType": "column",
                    "title": "Stage Latency (ms)",
                    "categories": ["Plan", "Compile", "OOXML", "QA"],
                    "series": [
                        {"name": "v1 Legacy", "values": [42, 165, 110, 88]},
                        {"name": "v2 Rust", "values": [11, 38, 24, 19]}
                    ]
                },
                "bullets": [
                    "原生 OOXML 柱状图：在 PowerPoint / WPS 中双击即可修改数值",
                    "中英混排零溢出：内置排版 QA 与多页视觉 Contact Sheet 自检"
                ],
                "notes": "[Analyst]: 柱状图数据以原生 OOXML 写入，编辑后支持按页缓存秒级增量重渲染。"
            },
            {
                "layout": "table_summary",
                "title": "负责人与 Worker 协作矩阵 · Role Split",
                "table": {
                    "headers": ["阶段 Stage", "负责人 Coordinator", "执行 Worker (L2)"],
                    "rows": [
                        ["大纲与报价", "规划分镜 + 一次性报价审批", "自动继承已批预算上限"],
                        ["本地生产", "拆解章节与分镜并行派发", "零成本免审批直出 PPT/视频"],
                        ["视觉验收", "Contact Sheet + QA 终审", "交付前自动自检并瘦身回执"]
                    ]
                },
                "notes": "[Host]: 负责人专注规划、预算门禁与视觉终审，Worker 并行生产零死锁。"
            },
            {
                "layout": "process",
                "title": "四步确定性闭环 · Verified Workflow",
                "items": [
                    {"label": "01 Plan", "detail": "结构化大纲与对比度主题"},
                    {"label": "02 Produce", "detail": "导出可编辑 PPTX 与侧车清单"},
                    {"label": "03 Narrate", "detail": "按页缓存配音、动效与矢量字幕"},
                    {"label": "04 Inspect", "detail": "Contact Sheet 逐页逐帧验货"}
                ],
                "notes": "[Host]: 四步全链路确定性执行，改一页备注仅重算该页音频与字幕。"
            },
            {
                "layout": "closing",
                "title": "即刻体验 · Ready to Ship",
                "subtitle": "在 Slide Studio 在线精修图表表格，一键导出带字幕讲解视频",
                "bullets": ["支持 8 套对比度安全主题 · Undo/Redo 历史回退 · 视频字幕单段重配音"],
                "notes": "[Analyst]: 感谢观看，立即打开 Slide Studio 体验无缝精修与视频导出。"
            }
        ]
    });

    let export_receipt =
        deck_composer::export_deck_with_sidecar(&deck_payload).expect("export bilingual deck");
    assert_eq!(export_receipt["ok"], true, "export: {export_receipt}");
    assert_eq!(export_receipt["slide_count"], 6);
    assert_eq!(export_receipt["pptx_qa"]["ok"], true);
    assert_eq!(export_receipt["pptx_qa"]["nativeCharts"], 1);
    assert_eq!(export_receipt["pptx_qa"]["nativeTables"], 1);
    assert!(
        export_receipt["pptx_qa"]["editableTextBoxes"]
            .as_u64()
            .unwrap_or(0)
            >= 12
    );

    // Verify real OOXML zip structure contains native chart XML & speaker notes XML
    {
        let raw_zip = std::fs::read(&out_pptx).expect("read pptx bytes");
        assert!(raw_zip.starts_with(b"PK\x03\x04"), "valid zip header");
        let needle_chart = b"ppt/charts/chart";
        let needle_notes = b"ppt/notesSlides/notesSlide";
        assert!(
            raw_zip
                .windows(needle_chart.len())
                .any(|w| w == needle_chart),
            "missing native OOXML chart xml entry in pptx"
        );
        assert!(
            raw_zip
                .windows(needle_notes.len())
                .any(|w| w == needle_notes),
            "missing speaker notesSlide xml entry in pptx"
        );
    }

    // Export all 6 slide HTMLs to real 1280x720 PNGs + multi-slide contact sheet for visual audit
    let mut slide_htmls = Vec::new();
    for page in 1..=6 {
        let html = deck_composer::render_deck_page_html_from_disk(&out_pptx, page)
            .expect("render slide html")
            .expect("page exists");
        slide_htmls.push((html, 1280u32, 720u32, false));
    }
    let slide_pngs =
        rasterize_html_batch_with_chromium(&chrome, &slide_htmls).expect("render 6 slide pngs");
    assert_eq!(slide_pngs.len(), 6);
    for (idx, bytes) in slide_pngs.iter().enumerate() {
        std::fs::write(dir.join(format!("slide_{:02}.png", idx + 1)), bytes).unwrap();
    }
    let deck_sheet = dir.join("deck_contact_sheet.jpg");
    deck_composer::render_deck_contact_sheet_with(
        &out_pptx,
        &deck_sheet,
        None,
        640,
        super::typography::rasterize_html_batch_default,
    )
    .expect("deck contact sheet");
    assert!(deck_sheet.is_file());

    // Render full narrated MP4 with Ken Burns, CJK TrueType lower-thirds & burned subtitles, ducked BGM
    let out_mp4 = dir.join("bilingual_deck.mp4");
    let (vid_w, vid_h, vid_fps) = if keep_artifacts {
        (1280u32, 720u32, 24.0f64)
    } else {
        (640u32, 360u32, 12.0f64)
    };
    let req = NarratedDeckRequest::from_payload(
        &json!({
            "deck_path": out_pptx.to_string_lossy(),
            "out_mp4": out_mp4.to_string_lossy(),
            "width": vid_w,
            "height": vid_h,
            "fps": vid_fps,
            "tts_backend": "local",
            "bgm_preset": "ambient_editorial",
            "ken_burns": true,
            "burn_subtitles": true,
            "lower_third": true,
            "transition": "crossfade",
            "transition_frames": 6,
            "target_lufs": -14.0
        }),
        &dir,
    )
    .expect("parse narrated req");

    let run1 = render_narrated_deck(&req, &ffmpeg, None, None).expect("render narrated deck run 1");
    assert_eq!(run1["ok"], true, "run1: {run1}");
    assert_eq!(run1["slide_count"], 6);
    assert_eq!(run1["typography_engine"], "chromium_truetype_vector");
    assert_eq!(run1["budget_mode"], "zero_cost_local");
    assert!(out_mp4.is_file() && std::fs::metadata(&out_mp4).unwrap().len() > 20_000);
    let vtt_path = PathBuf::from(run1["subtitle_vtt_path"].as_str().unwrap());
    let srt_path = PathBuf::from(run1["subtitle_srt_path"].as_str().unwrap());
    assert!(vtt_path.is_file() && srt_path.is_file());
    let vtt_body = std::fs::read_to_string(&vtt_path).unwrap();
    assert!(vtt_body.contains("欢迎来到 ToFu 2.0"));
    if let Some(has_audio) = run1["av_qa"]["has_audio"].as_bool() {
        assert!(has_audio, "mp4 must have audio track: {}", run1["av_qa"]);
    }
    assert_eq!(run1["audio_qa"]["is_silent"], false);

    // Edit ONLY Page 2 notes -> re-run must hit 6/6 frame cache and 5/6 audio cache!
    let patched = deck_composer::patch_deck_from_payload(&json!({
        "path": out_pptx.to_string_lossy(),
        "page": 2,
        "notes": "[Analyst]: 导出提速三点四倍，修改单页备注仅重算本页音频，其余五页命中缓存。"
    }))
    .expect("patch page 2 notes");
    assert_eq!(patched["ok"], true);
    let run2 = render_narrated_deck(&req, &ffmpeg, None, None).expect("render narrated deck run 2");
    assert_eq!(run2["ok"], true, "run2: {run2}");
    assert_eq!(
        run2["cache"]["frame_hits"], 6,
        "all 6 frames must hit cache when only speaker notes changed: {}",
        run2["cache"]
    );
    assert_eq!(
        run2["cache"]["audio_hits"], 5,
        "5 of 6 untouched pages must hit audio cache: {}",
        run2["cache"]
    );

    // Video Theater subtitle inspection & single-segment incremental re-dub roundtrip
    let subs = inspect_video_subtitles(&out_mp4).expect("inspect video subtitles");
    assert_eq!(subs["can_redub"], true);
    let mut cues = subs["cues"].as_array().cloned().unwrap();
    assert_eq!(cues.len(), 6);
    cues[0]["text"] = json!("欢迎来到 ToFu 2.0 实机验收，已通过字幕校对与增量重配音。");
    let redubbed = update_video_subtitles(
        &out_mp4,
        &cues,
        true,
        Some(&ffmpeg),
        ffprobe.as_deref(),
        None,
        None,
    )
    .expect("incremental video theater redub");
    assert_eq!(redubbed["ok"], true, "redubbed: {redubbed}");
    assert_eq!(redubbed["redubbed"], true);
    assert_eq!(redubbed["cache"]["frame_hits"], 6);
    assert_eq!(redubbed["cache"]["audio_hits"], 5);

    if keep_artifacts {
        let summary = json!({
            "export_receipt": export_receipt,
            "run1": run1,
            "run2_incremental_cache": run2["cache"],
            "redub_cache": redubbed["cache"],
        });
        std::fs::write(
            dir.join("audit_summary.json"),
            serde_json::to_string_pretty(&summary).unwrap(),
        )
        .unwrap();
    } else {
        let _ = std::fs::remove_dir_all(&dir);
    }
}
