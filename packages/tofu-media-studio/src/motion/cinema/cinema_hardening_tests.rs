use super::*;
use crate::motion::cinema::image_ops::{normalize_figure_asset_raster, reflect_index};
use crate::motion::cinema::narrated_deck::{
    render_narrated_deck, NarratedDeckRequest, SegmentTtsFn, SynthesizedClip,
};
use crate::motion::cinema::process_utils::{
    parse_proc_stat_pgid, should_signal_process_group, validate_safe_filename_component,
};
use crate::motion::cinema::score::{write_wav_file, AudioBuffer};
use crate::slides::deck_composer::export_deck_with_sidecar;
use std::io::Cursor;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

fn make_hardening_temp_dir(label: &str) -> PathBuf {
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "tofu-cinema-hardening-{label}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create hardening temp dir");
    dir
}

#[test]
fn reflect_index_handles_isize_min_max_and_all_boundaries_without_overflow_or_loop() {
    assert_eq!(reflect_index(isize::MIN, 0), 0);
    assert_eq!(reflect_index(isize::MIN, 1), 0);
    assert_eq!(reflect_index(isize::MIN, 10), {
        let max = 9i128;
        let rem = (isize::MIN as i128).rem_euclid(18);
        (if rem <= max { rem } else { 18 - rem }) as usize
    });
    assert!(reflect_index(isize::MIN, 10) < 10);
    assert!(reflect_index(isize::MAX, 10) < 10);
    assert!(reflect_index(isize::MIN, 2) < 2);
    assert!(reflect_index(isize::MAX, 2) < 2);

    // Exact triangle-wave sequence for len=4 (0,1,2,3,2,1,0,1,...).
    let expected = [
        (-6, 0),
        (-5, 1),
        (-4, 2),
        (-3, 3),
        (-2, 2),
        (-1, 1),
        (0, 0),
        (1, 1),
        (2, 2),
        (3, 3),
        (4, 2),
        (5, 1),
        (6, 0),
        (7, 1),
    ];
    for (idx, exp) in expected {
        assert_eq!(reflect_index(idx, 4), exp, "idx={idx}");
    }
}

#[test]
fn process_group_guard_and_safe_filename_validator_reject_unsafe_inputs() {
    assert!(!should_signal_process_group(0, 100, Some(50)));
    assert!(!should_signal_process_group(1, 100, Some(50)));
    assert!(!should_signal_process_group(u32::MAX, 100, Some(50)));
    assert!(!should_signal_process_group(100, 100, Some(50)));
    assert!(!should_signal_process_group(50, 100, Some(50)));
    assert!(!should_signal_process_group(200, 100, None));
    assert!(should_signal_process_group(200, 100, Some(50)));
    assert_eq!(
        parse_proc_stat_pgid("1234 (my (weird) proc) S 10 4321 99"),
        Some(4321)
    );

    for bad in [
        "", " ", ".", "..", "../x", "a/b", "a\\b", "a..b", "a:b", "x\0y", "x\ny",
    ] {
        assert!(
            validate_safe_filename_component(bad, "test").is_err(),
            "expected invalid component for {bad:?}"
        );
    }
    for ok in ["warm_ambient", "narration", "bus-1", "tech.pulse"] {
        assert!(
            validate_safe_filename_component(ok, "test").is_ok(),
            "expected valid component for {ok:?}"
        );
    }
}

#[test]
fn normalize_figure_asset_raster_is_atomic_under_concurrent_writes() {
    let dir = make_hardening_temp_dir("raster-atomic");
    let mut png_bytes = Vec::new();
    let img = image::RgbaImage::from_pixel(16, 12, image::Rgba([20, 40, 80, 255]));
    image::DynamicImage::ImageRgba8(img)
        .write_to(&mut Cursor::new(&mut png_bytes), image::ImageFormat::Png)
        .unwrap();
    let bytes = Arc::new(png_bytes);
    let target = Arc::new(dir.join("figure.png"));

    let mut handles = Vec::new();
    for _ in 0..8 {
        let b = Arc::clone(&bytes);
        let t = Arc::clone(&target);
        handles.push(thread::spawn(move || {
            for _ in 0..8 {
                let (w, h) = normalize_figure_asset_raster(&b, &t, 8).expect("atomic raster save");
                assert_eq!((w, h), (8, 6));
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    assert!(target.is_file());
    let leaked_tmp = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(Result::ok)
        .any(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name.contains(".tmp")
        });
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        !leaked_tmp,
        "temp files leaked from normalize_figure_asset_raster"
    );
}

#[cfg(unix)]
fn write_exec_script(path: &Path, body: &str) {
    crate::motion::cinema::bounded_command_tests::write_script(path, body);
}

#[cfg(unix)]
fn pid_exists(pid: u32) -> bool {
    let proc_stat = PathBuf::from(format!("/proc/{pid}/stat"));
    if let Ok(stat) = std::fs::read_to_string(&proc_stat) {
        if let Some(after) = stat.rfind(')') {
            let state = stat[after + 1..].trim_start().chars().next();
            if matches!(state, Some('Z' | 'X')) {
                return false;
            }
        }
        return true;
    }
    Command::new("/bin/kill")
        .args(["-0", "--", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[cfg(unix)]
fn wait_for_pid_death(pid: u32, max_wait: Duration) -> bool {
    let deadline = Instant::now() + max_wait;
    while Instant::now() < deadline {
        if !pid_exists(pid) {
            return true;
        }
        thread::sleep(Duration::from_millis(20));
    }
    !pid_exists(pid)
}

#[cfg(unix)]
#[test]
fn early_exiting_child_with_grandchild_holding_pipes_respects_min_reap_grace_and_kills_pgid() {
    let dir = make_hardening_temp_dir("min-grace-killpg");
    let gc_pid_file = dir.join("grandchild.pid");
    let script = dir.join("spawn_grandchild.sh");
    // Leader exits immediately after spawning a 30s grandchild that holds stdout/stderr open.
    write_exec_script(
        &script,
        &format!(
            "#!/bin/sh\nsleep 30 &\necho $! > '{}'\nexit 0\n",
            gc_pid_file.display()
        ),
    );

    // 1. run_command_bounded with a huge 60s timeout MUST NOT wait 60s (previously `.max` hung!).
    let started = Instant::now();
    let mut cmd = Command::new(&script);
    let res = run_command_bounded(
        &mut cmd,
        Duration::from_secs(60),
        4096,
        4096,
        "test::grandchild_bounded",
    );
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(3),
        "run_command_bounded hung past REAP_GRACE ({elapsed:?})"
    );
    assert!(
        res.is_err(),
        "grandchild holding pipes open should time out pipe join cleanly"
    );
    if let Ok(raw_pid) = std::fs::read_to_string(&gc_pid_file) {
        if let Ok(pid) = raw_pid.trim().parse::<u32>() {
            assert!(
                wait_for_pid_death(pid, Duration::from_secs(2)),
                "grandchild pid {pid} survived killpg in run_command_bounded"
            );
        }
    }

    // 2. StderrBoundedChild with a huge 60s timeout MUST also finish within REAP_GRACE & kill pgid.
    let gc_pid_file2 = dir.join("grandchild2.pid");
    let script2 = dir.join("spawn_grandchild_stdin.sh");
    write_exec_script(
        &script2,
        &format!(
            "#!/bin/sh\nsleep 30 </dev/null >/dev/null &\necho $! > '{}'\nexit 0\n",
            gc_pid_file2.display()
        ),
    );
    let started2 = Instant::now();
    let mut cmd2 = Command::new(&script2);
    let res2 = run_command_with_stdin_bounded(
        &mut cmd2,
        Duration::from_secs(60),
        4096,
        "test::grandchild_stdin",
        |_stdin| Ok(()),
    );
    let elapsed2 = started2.elapsed();
    assert!(
        elapsed2 < Duration::from_secs(3),
        "StderrBoundedChild hung past REAP_GRACE ({elapsed2:?})"
    );
    assert!(res2.is_err());
    if let Ok(raw_pid) = std::fs::read_to_string(&gc_pid_file2) {
        if let Ok(pid) = raw_pid.trim().parse::<u32>() {
            assert!(
                wait_for_pid_death(pid, Duration::from_secs(2)),
                "grandchild pid {pid} survived killpg in StderrBoundedChild"
            );
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn typography_cdp_rasterizer_kills_grandchild_process_group_on_timeout() {
    let dir = make_hardening_temp_dir("cdp-killpg");
    let gc_pid_file = dir.join("cdp_gc.pid");
    let fake_chromium = dir.join("fake-chromium");
    // Fake chromium spawns a grandchild holding fd 4 (CDP stdout) open and hangs.
    write_exec_script(
        &fake_chromium,
        &format!(
            "#!/bin/sh\nsleep 30 &\necho $! > '{}'\nexec sleep 30\n",
            gc_pid_file.display()
        ),
    );
    let started = Instant::now();
    let items = vec![("<div>hi</div>".to_string(), 64, 64, false)];
    let err = typography::rasterize_html_batch_with_limits(
        &fake_chromium,
        &items,
        Duration::from_millis(200),
        64 * 1024,
    )
    .expect_err("hanging fake chromium must time out");
    let elapsed = started.elapsed();
    assert_eq!(err.kind(), io::ErrorKind::TimedOut, "err={err}");
    assert!(
        elapsed < Duration::from_secs(3),
        "thread::scope hung waiting on grandchild holding CDP fd 4 ({elapsed:?})"
    );
    if let Ok(raw_pid) = std::fs::read_to_string(&gc_pid_file) {
        if let Ok(pid) = raw_pid.trim().parse::<u32>() {
            assert!(
                wait_for_pid_death(pid, Duration::from_secs(2)),
                "CDP grandchild pid {pid} survived process-group kill"
            );
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn narrated_deck_rejects_bgm_preset_traversal_and_does_not_poison_auto_provider_cache() {
    let dir = make_hardening_temp_dir("narrated-hardening");
    let deck_pptx = dir.join("deck.pptx");
    export_deck_with_sidecar(&json!({
        "out_path": deck_pptx.to_string_lossy(),
        "title": "Cache Test",
        "skip_layout_qa": true,
        "slides": [{
            "layout": "cover",
            "title": "Hello World",
            "notes": "Welcome to the test deck."
        }]
    }))
    .expect("export deck");

    // Fake ffmpeg + sibling ffprobe so the test runs deterministically whether or not
    // host `ffprobe` is installed on PATH.
    let fake_ffmpeg = dir.join("fake-ffmpeg");
    write_exec_script(
        &fake_ffmpeg,
        "#!/bin/sh\ncat >/dev/null\nout=\"\"\nfor arg in \"$@\"; do out=\"$arg\"; done\nif [ -n \"$out\" ] && [ \"$out\" != \"-\" ]; then\n  printf 'FTYPMP4' > \"$out\"\nfi\nexit 0\n",
    );
    let fake_ffprobe = dir.join("ffprobe");
    write_exec_script(
        &fake_ffprobe,
        "#!/bin/sh\nprintf '{\"streams\":[{\"codec_type\":\"video\"},{\"codec_type\":\"audio\"}],\"format\":{}}\\n'\nexit 0\n",
    );

    // 1x1 PNG frame stub for rasterizer.
    let mut tiny_png = Vec::new();
    let img = image::RgbaImage::from_pixel(32, 18, image::Rgba([255, 255, 255, 255]));
    image::DynamicImage::ImageRgba8(img)
        .write_to(&mut Cursor::new(&mut tiny_png), image::ImageFormat::Png)
        .unwrap();
    let rasterizer = |items: &[(String, u32, u32, bool)]| -> io::Result<Vec<Vec<u8>>> {
        Ok(vec![tiny_png.clone(); items.len()])
    };

    // 1. Unsafe bgm_preset traversal is rejected cleanly.
    let out_bad = dir.join("bad_bgm.mp4");
    let mut bad_req = NarratedDeckRequest::from_payload(
        &json!({
            "deck_path": deck_pptx.to_string_lossy(),
            "out_path": out_bad.to_string_lossy(),
            "width": 32,
            "height": 18,
            "fps": 10.0,
            "tts_backend": "paced",
            "bgm_preset": "../escaped_bgm",
            "burn_subtitles": false,
            "ken_burns": false,
            "lower_third": false,
        }),
        &dir,
    )
    .expect("parse req");
    bad_req.bgm_preset = Some("../escaped_bgm".to_string());
    let bgm_err = render_narrated_deck(&bad_req, &fake_ffmpeg, Some(&rasterizer), None)
        .expect_err("unsafe bgm_preset must be rejected");
    assert!(
        bgm_err.contains("bgm_preset") || bgm_err.contains("single safe filename component"),
        "{bgm_err}"
    );

    // 2. Transient provider failure in "auto" mode MUST NOT poison the "auto_provider" cache slot!
    let out_mp4 = dir.join("narrated.mp4");
    let req = NarratedDeckRequest::from_payload(
        &json!({
            "deck_path": deck_pptx.to_string_lossy(),
            "out_path": out_mp4.to_string_lossy(),
            "width": 32,
            "height": 18,
            "fps": 10.0,
            "tts_backend": "auto",
            "bgm_preset": "none",
            "burn_subtitles": false,
            "ken_burns": false,
            "lower_third": false,
        }),
        &dir,
    )
    .expect("parse auto req");

    // Prepare a real valid WAV clip to return when the provider recovers.
    let prov_wav_path = dir.join("provider_sample.wav");
    write_wav_file(&AudioBuffer::new(48_000, 2, 24_000), &prov_wav_path).unwrap();
    let prov_wav_bytes = std::fs::read(&prov_wav_path).unwrap();

    let calls = AtomicUsize::new(0);
    let flaky_synth: SegmentTtsFn<'_> = &|_seg_id, _speaker, _voice, _speed, _instr, _text| {
        let n = calls.fetch_add(1, Ordering::SeqCst);
        if n == 0 {
            Err("transient 503 rate limit".to_string())
        } else {
            Ok(SynthesizedClip {
                bytes: prov_wav_bytes.clone(),
                ext: "wav".to_string(),
                provider: "openai".to_string(),
                model: "gpt-4o-mini-tts".to_string(),
                tier: "provider_verified".to_string(),
            })
        }
    };

    // Run 1: provider fails transiently -> falls back without poisoning `"auto_provider"` cache.
    let run1 = render_narrated_deck(&req, &fake_ffmpeg, Some(&rasterizer), Some(flaky_synth))
        .expect("run 1 should succeed via fallback");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(run1["provider"].is_null(), "run1={run1}");

    // Run 2: provider is healthy again -> MUST NOT hit poisoned cache; calls provider & caches it!
    let run2 = render_narrated_deck(&req, &fake_ffmpeg, Some(&rasterizer), Some(flaky_synth))
        .expect("run 2 should succeed via recovered provider");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "auto_provider cache was poisoned by fallback! run2={run2}"
    );
    assert_eq!(
        run2["provider"].as_str(),
        Some("openai/gpt-4o-mini-tts"),
        "run2={run2}"
    );

    // Run 3: now that real provider audio is cached, run 3 gets a cache hit (calls stays 2)!
    let run3 = render_narrated_deck(&req, &fake_ffmpeg, Some(&rasterizer), Some(flaky_synth))
        .expect("run 3 should hit verified provider cache");
    assert_eq!(calls.load(Ordering::SeqCst), 2, "run3={run3}");
    assert_eq!(run3["audio_cache_hits"], json!(1), "run3={run3}");

    let _ = std::fs::remove_dir_all(&dir);
}
