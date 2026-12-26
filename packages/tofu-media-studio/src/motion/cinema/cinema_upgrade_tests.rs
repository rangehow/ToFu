//! Regression and feature specs for currency-aware budgeting, cross-resolution
//! first-frame scaling, multi-title per-shot arc typography, per-shot framing/grading
//! controls, side-by-side comparison, and Process-vs-Output showcase composition.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::json;

use super::anchor_lock::{lock_plates_batch, AnchorMode, PlateLockRecord};
use super::budget::{build_cost_quote, CostQuoteItem, CostQuoteRequest, MediaSpendKind};
use super::compare::{
    compose_ab_comparison_frames_with_options, ComparisonFitMode, ComparisonLayout,
    ComparisonOptions,
};
use super::compositor::render_cutlist_frames;
use super::cutlist::{prepare_first_frame, CinemaCutList};
use super::image_ops::{save_rgb_f32, RgbF32};
use super::showcase::ShowcaseSpec;

static SEQ: AtomicU64 = AtomicU64::new(0);

fn temp_test_dir(tag: &str) -> PathBuf {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "tofu-cinema-upgrade-{tag}-{}-{n}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn synthetic_parabola_plate(
    w: usize,
    h: usize,
    c: f64,
    t: f64,
    s: f64,
    top_rgb: [f32; 3],
    bot_rgb: [f32; 3],
) -> RgbF32 {
    let mut img = RgbF32::zeros(w, h);
    for x in 0..w {
        let u = (x as f64 / (w.saturating_sub(1).max(1)) as f64) * 2.0 - 1.0;
        let y_arc = (c + t * u + s * u * u) * h as f64;
        for y in 0..h {
            let rgb = if (y as f64) < y_arc { top_rgb } else { bot_rgb };
            img.set(x, y, rgb);
        }
    }
    img
}

#[test]
fn budget_quote_handles_cny_models_without_mislabelling_as_usd_and_supports_explicit_fx() {
    let native_req = CostQuoteRequest {
        items: vec![CostQuoteItem {
            kind: MediaSpendKind::Video,
            creator_id: "bytedance".into(),
            model_id: "doubao-seedance-2-5-260628".into(),
            tier: Some("1080p".into()),
            count: 2,
            duration_s: Some(4.0),
            explicit_unit_price_usd: None,
        }],
        retry_multiplier: 1.5,
        budget_cap_usd: Some(5.0),
        cny_per_usd: None,
        project_dir: None,
    };
    let native_quote = build_cost_quote(&native_req).unwrap();
    assert_eq!(native_quote["pricing_known"], true);
    assert_eq!(native_quote["usd_equivalent_known"], false);
    assert_eq!(native_quote["currency"], "CNY");
    assert_eq!(native_quote["base_total_usd"].as_f64().unwrap(), 0.0);
    let cny_total = native_quote["totals_by_currency"]["CNY"].as_f64().unwrap();
    assert!(
        (cny_total - 29.92).abs() < 0.05,
        "expected 8s * 3.74 CNY = 29.92 CNY, got {cny_total}"
    );
    assert_eq!(native_quote["items"][0]["native_currency"], "CNY");
    assert!(native_quote["items"][0]["subtotal_usd"].is_null());
    for alt in native_quote["cheaper_alternatives"].as_array().unwrap() {
        assert_eq!(alt["alternative"]["currency"], "CNY");
    }

    let fx_req = CostQuoteRequest {
        cny_per_usd: Some(7.2),
        ..native_req
    };
    let fx_quote = build_cost_quote(&fx_req).unwrap();
    assert_eq!(fx_quote["pricing_known"], true);
    assert_eq!(fx_quote["usd_equivalent_known"], true);
    assert_eq!(fx_quote["currency"], "USD");
    let usd_total = fx_quote["base_total_usd"].as_f64().unwrap();
    assert!(
        (usd_total - (29.92 / 7.2)).abs() < 0.02,
        "expected ~4.1556 USD, got {usd_total}"
    );
    assert_eq!(fx_quote["exceeds_budget_cap"], true);
}

#[test]
fn prepare_first_frame_rescales_framing_across_target_resolutions() {
    let dir = temp_test_dir("first_frame_rescale");
    let plate = synthetic_parabola_plate(
        640,
        360,
        0.44,
        0.01,
        0.18,
        [0.82, 0.86, 0.90],
        [0.14, 0.18, 0.22],
    );
    let plate_path = dir.join("plate.png");
    save_rgb_f32(&plate, &plate_path, 95).unwrap();

    let lock_path = dir.join("lock.json");
    lock_plates_batch(
        &[("p1".to_string(), plate_path.clone())],
        AnchorMode::ConvexArc,
        1920,
        1080,
        0.5,
        0.505,
        0.14,
        4.0,
        &BTreeMap::new(),
        &lock_path,
        None,
    )
    .unwrap();

    let records: BTreeMap<String, PlateLockRecord> =
        serde_json::from_slice(&std::fs::read(&lock_path).unwrap()).unwrap();
    let rec = &records["p1"];
    assert_eq!(rec.canvas_width, Some(1920));
    assert_eq!(rec.canvas_height, Some(1080));

    let ff_1080 = dir.join("ff_1080.png");
    let ff_720 = dir.join("ff_720.png");
    let r1080 =
        prepare_first_frame(&plate_path, rec, 1920, 1080, 0.5, 0.505, false, &ff_1080).unwrap();
    let r720 =
        prepare_first_frame(&plate_path, rec, 1280, 720, 0.5, 0.505, false, &ff_720).unwrap();
    let s1080 = r1080["scale"].as_f64().unwrap();
    let s720 = r720["scale"].as_f64().unwrap();
    let expected_ratio = 1280.0 / 1920.0;
    assert!(
        ((s720 / s1080) - expected_ratio).abs() < 0.02,
        "720p first-frame scale should rescale proportionally (s1080={s1080}, s720={s720})"
    );

    let mut legacy_rec = rec.clone();
    legacy_rec.canvas_width = None;
    legacy_rec.canvas_height = None;
    let ff_720_legacy = dir.join("ff_720_legacy.png");
    let r720_legacy = prepare_first_frame(
        &plate_path,
        &legacy_rec,
        1280,
        720,
        0.5,
        0.505,
        false,
        &ff_720_legacy,
    )
    .unwrap();
    assert!(
        (r720_legacy["scale"].as_f64().unwrap() - s720).abs() < 0.02,
        "legacy lock record should produce identical rescaled first frame"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn multi_title_overlays_conform_per_shot_with_ink_contrast_and_per_shot_controls() {
    let dir = temp_test_dir("multi_title_per_shot");
    let dark_sky = synthetic_parabola_plate(
        160,
        90,
        0.50,
        0.02,
        0.10,
        [0.08, 0.10, 0.14],
        [0.25, 0.20, 0.18],
    );
    let bright_sky = synthetic_parabola_plate(
        160,
        90,
        0.50,
        -0.02,
        0.16,
        [0.92, 0.90, 0.86],
        [0.18, 0.22, 0.28],
    );
    let p1 = dir.join("dark.png");
    let p2 = dir.join("bright.png");
    save_rgb_f32(&dark_sky, &p1, 95).unwrap();
    save_rgb_f32(&bright_sky, &p2, 95).unwrap();

    let cutlist: CinemaCutList = serde_json::from_value(json!({
        "version": 1,
        "width": 160,
        "height": 90,
        "fps": 24.0,
        "grade": {"enabled": true, "soften": false, "chroma_scale": 1.0},
        "title_overlays": [
            {
                "text": "DISCOVER",
                "start_frame": 0,
                "end_frame": 6,
                "y_offset_px": -14.0,
                "scale": 2,
                "scale_end": 3,
                "color_rgb": [0.98, 0.97, 0.94],
                "color_rgb_dark": [0.10, 0.09, 0.08],
                "hard_cut_alpha": true
            },
            {
                "text": "CHINA",
                "start_frame": 6,
                "end_frame": 10,
                "y_offset_px": -14.0,
                "scale": 3,
                "color_rgb": [0.98, 0.97, 0.94],
                "color_rgb_dark": [0.10, 0.09, 0.08],
                "hard_cut_alpha": true
            }
        ],
        "shots": [
            {
                "id": "s1",
                "modality": "still",
                "source_path": p1,
                "frames": 4,
                "push_ease": 0.08,
                "flip_x": true,
                "chroma_scale": 0.6,
                "title_ink": "light"
            },
            {
                "id": "s2",
                "modality": "still",
                "source_path": p2,
                "frames": 6,
                "sag_target": 0.18,
                "max_scale": 1.3,
                "dy_offset_px": 2.0,
                "title_ink": "dark"
            }
        ]
    }))
    .unwrap();
    assert_eq!(cutlist.all_title_overlays().len(), 2);
    let (frames, receipt) =
        render_cutlist_frames(&cutlist, &BTreeMap::new(), &dir, None, None).unwrap();
    assert_eq!(frames.len(), 10);
    assert_eq!(receipt["ok"], true);
    let mut max_dark_sky_luma = 0.0f32;
    for y in 18..42 {
        for x in 35..125 {
            max_dark_sky_luma = max_dark_sky_luma.max(frames[1].get(x, y)[0]);
        }
    }
    assert!(
        max_dark_sky_luma > 0.45,
        "expected bright title ink over dark sky, got max={max_dark_sky_luma}"
    );
    let mut min_bright_sky_luma = 1.0f32;
    for y in 18..42 {
        for x in 35..125 {
            min_bright_sky_luma = min_bright_sky_luma.min(frames[7].get(x, y)[0]);
        }
    }
    assert!(
        min_bright_sky_luma < 0.55,
        "expected dark title ink over bright sky, got min={min_bright_sky_luma}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn side_by_side_comparison_and_showcase_spec_validate_and_compose() {
    let left = vec![synthetic_parabola_plate(
        80,
        46,
        0.5,
        0.0,
        0.0,
        [0.9, 0.2, 0.2],
        [0.9, 0.2, 0.2],
    )];
    let right = vec![synthetic_parabola_plate(
        80,
        46,
        0.5,
        0.0,
        0.0,
        [0.15, 0.55, 0.95],
        [0.15, 0.55, 0.95],
    )];
    let opts = ComparisonOptions {
        layout: ComparisonLayout::SideBySide,
        split_ratio: 0.4,
        fit_mode: ComparisonFitMode::Contain,
        show_motion_bars: false,
        show_labels: false,
        divider_px: 2,
        ..ComparisonOptions::default()
    };
    let composed = compose_ab_comparison_frames_with_options(
        &left, &right, "AGENT", "OUTPUT", 200, 100, &opts,
    );
    assert_eq!(composed.len(), 1);
    assert_eq!(composed[0].width, 200);
    assert_eq!(composed[0].height, 100);
    let lp = composed[0].get(40, 50);
    let rp = composed[0].get(140, 50);
    assert!(
        lp[0] > 0.7 && lp[2] < 0.3,
        "expected red left pane, got {lp:?}"
    );
    assert!(
        rp[2] > 0.7 && rp[0] < 0.3,
        "expected blue right pane, got {rp:?}"
    );

    let spec: ShowcaseSpec = serde_json::from_value(json!({
        "width": 1280,
        "height": 720,
        "fps": 24.0,
        "split_ratio": 0.40,
        "audio_normalize_lufs": -14.0,
        "left_segments": [
            {"id": "l1", "kind": "video", "source_path": "agent_24fps.mp4", "frames": 24}
        ],
        "left_panels": [
            {"id": "p1", "start_frame": 0, "end_frame": 24, "html": "<html><body>Agent</body></html>"}
        ],
        "right_segments": [
            {"id": "s1", "kind": "still", "source_path": "plate.png", "frames": 24, "overlay_arc_y": 0.505}
        ]
    }))
    .unwrap();
    assert!(spec.validate().is_empty());
    assert_eq!(spec.total_frames(), 24);

    let bad_spec: ShowcaseSpec = serde_json::from_value(json!({
        "width": 1280,
        "height": 720,
        "fps": 24.0,
        "audio_normalize_lufs": -2.0,
        "left_segments": [
            {"id": "l_bad", "kind": "video", "frames": 10}
        ],
        "right_segments": [
            {"id": "s1", "kind": "still", "source_path": "plate.png", "frames": 10}
        ]
    }))
    .unwrap();
    let errs = bad_spec.validate();
    assert!(errs.iter().any(|e| e.contains("left_segments[0]")));
    assert!(errs.iter().any(|e| e.contains("audio_normalize_lufs")));
}

#[test]
fn film_finish_living_backdrop_transitions_and_rust_fft_bands_work() {
    use super::cutlist::ShotTransition;
    use super::finish::{
        apply_film_finish, apply_living_backdrop, blend_cinema_transition, extract_frame_fft_bands,
        FilmFinishSpec,
    };
    use super::score::AudioBuffer;

    // 1. Film finish darkens corners more than center and stays deterministic across identical calls.
    let mut a = synthetic_parabola_plate(96, 64, 0.5, 0.0, 0.0, [0.8, 0.8, 0.8], [0.8, 0.8, 0.8]);
    let mut b = a.clone();
    let finish = FilmFinishSpec {
        vignette_strength: 0.35,
        grain_strength: 0.015,
        warm_tint: [1.02, 1.0, 0.96],
        seed: 42,
    };
    apply_film_finish(&mut a, &finish, 7);
    apply_film_finish(&mut b, &finish, 7);
    assert_eq!(
        a.data, b.data,
        "film finish must be deterministic per frame"
    );
    let center = a.get(48, 32)[0];
    let corner = a.get(0, 0)[0];
    assert!(
        corner < center - 0.15,
        "optical vignette must attenuate corners (center={center}, corner={corner})"
    );

    // 2. Living backdrop blurs high-frequency stripe and dims toward warm obsidian scrim.
    let mut stripe = RgbF32::zeros(64, 48);
    for y in 0..48 {
        for x in 0..64 {
            let v = if x % 2 == 0 { 1.0 } else { 0.0 };
            stripe.set(x, y, [v, v, v]);
        }
    }
    let velvet = apply_living_backdrop(&stripe, 8.0, 0.5, [0.04, 0.04, 0.03]);
    let c0 = velvet.get(32, 24)[0];
    let c1 = velvet.get(33, 24)[0];
    assert!(
        (c0 - c1).abs() < 0.08 && c0 < 0.35,
        "living backdrop must blur & dim sharply (c0={c0}, c1={c1})"
    );

    // 3. ZoomDissolve and SoftWipe blend cleanly without out-of-range pixels.
    let red = synthetic_parabola_plate(64, 48, 0.5, 0.0, 0.0, [0.9, 0.1, 0.1], [0.9, 0.1, 0.1]);
    let blue = synthetic_parabola_plate(64, 48, 0.5, 0.0, 0.0, [0.1, 0.2, 0.9], [0.1, 0.2, 0.9]);
    let zd = blend_cinema_transition(Some(&red), &blue, &ShotTransition::ZoomDissolve, 0.5);
    assert!(zd.get(32, 24)[0] > 0.35 && zd.get(32, 24)[2] > 0.35);
    let sw = blend_cinema_transition(Some(&red), &blue, &ShotTransition::SoftWipe, 0.5);
    // Left side of soft wipe is incoming (blue); right side is outgoing (red).
    assert!(sw.get(6, 24)[2] > sw.get(6, 24)[0]);
    assert!(sw.get(58, 24)[0] > sw.get(58, 24)[2]);

    // 4. Pure-Rust FFT band extractor returns exact frame count and elevated band at 440Hz tone.
    let sr = 48_000u32;
    let mut samples = Vec::with_capacity(sr as usize);
    for i in 0..sr as usize {
        let s = (2.0 * std::f32::consts::PI * 440.0 * i as f32 / sr as f32).sin() * 0.4;
        samples.push(s);
    }
    let buf = AudioBuffer {
        sample_rate: sr,
        channels: 1,
        samples,
    };
    let fft_val = extract_frame_fft_bands(&buf, 24.0, 28, Some(24));
    assert_eq!(fft_val["frames"], 24);
    assert_eq!(fft_val["bands"], 28);
    assert_eq!(fft_val["spec"].as_array().unwrap().len(), 24);
    let mid_frame = fft_val["spec"][12].as_array().unwrap();
    let max_band = mid_frame
        .iter()
        .filter_map(serde_json::Value::as_f64)
        .fold(0.0f64, f64::max);
    assert!(
        max_band > 0.5,
        "440Hz sine wave must energize FFT spectrum (max_band={max_band})"
    );
}
