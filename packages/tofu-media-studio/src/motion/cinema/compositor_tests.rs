use super::*;

#[test]
fn directory_preview_retains_only_the_requested_source_frame() {
    let dir = std::env::temp_dir().join(format!("cinema-sequence-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    for (name, value) in [("02.png", 230), ("00.jpg", 10), ("01.PNG", 120)] {
        image::RgbImage::from_pixel(16, 8, image::Rgb([value; 3]))
            .save(dir.join(name))
            .unwrap();
    }
    let cutlist: CinemaCutList = serde_json::from_value(json!({
        "version": 1, "shots": [{"id": "a", "modality": "frames", "source_path": ".", "frames": 3}]
    }))
    .unwrap();
    let load = |selection| {
        let source = load_shot_source(&cutlist.shots[0], &dir, None, &cutlist, selection).unwrap();
        let LoadedShotSource::Sequence(frames) = source else {
            panic!("expected frame sequence");
        };
        frames
    };
    let all = load(VideoFrames::All);
    assert_eq!(all.len(), 3);
    assert_eq!(all[1].to_raw_rgb24()[0], 120);
    assert_eq!(all[2].to_raw_rgb24()[0], 230);
    for index in [0, 1, usize::MAX] {
        let selected = load(VideoFrames::One(index));
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].data, all[index.min(2)].data);
    }
    assert!(load(VideoFrames::ValidateOnly).is_empty());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn dense_and_rescaled_overlays_keep_the_full_raster() {
    let mut layer = RgbaLayer {
        width: 64,
        height: 64,
        data: vec![255; 64 * 64 * 4],
    };
    assert!(matches!(
        layer.clone().prepare(64, 64),
        PreparedLayer::Full(_)
    ));
    layer.data[4..].fill(0);
    let scaled = layer.prepare(128, 128);
    let mut frame = RgbF32::zeros(128, 128);
    scaled.composite_onto(&mut frame, 1.0);
    assert_eq!(frame.get(1, 1), [1.0; 3]);
    assert_eq!(frame.get(2, 1), [0.0; 3]);
}

#[test]
fn prepared_typography_keeps_only_the_painted_span_of_each_row() {
    let cutlist: CinemaCutList = serde_json::from_value(json!({
        "version": 1, "width": 64, "height": 64,
        "shots": [{"id": "a", "modality": "still", "source_path": "a.png", "frames": 24}],
        "lower_thirds": [{"title": "Test", "start_frame": 0, "end_frame": 24}]
    }))
    .unwrap();
    let mut image = image::RgbaImage::from_pixel(64, 64, image::Rgba([255, 255, 255, 0]));
    image.put_pixel(37, 48, image::Rgba([0, 255, 0, 1]));
    image.put_pixel(38, 48, image::Rgba([255, 0, 0, 255]));
    image.put_pixel(63, 63, image::Rgba([0, 0, 255, 128]));
    let mut png = std::io::Cursor::new(Vec::new());
    image.write_to(&mut png, image::ImageFormat::Png).unwrap();
    let overlays = prebuild_typography_overlays(
        &cutlist,
        FrameRate::from_fps(cutlist.fps),
        &BTreeMap::new(),
        None,
        Some(&|_| Ok(vec![png.get_ref().clone()])),
    );
    let layer = &overlays.lower_thirds[0].1;
    let mut frame = RgbF32::zeros(64, 64);
    layer.composite_onto(&mut frame, 0.5);
    let mut expected = RgbF32::zeros(64, 64);
    expected.set(37, 48, [0.0, 0.5 / 255.0, 0.0]);
    expected.set(38, 48, [0.5, 0.0, 0.0]);
    expected.set(63, 63, [0.0, 0.0, 64.0 / 255.0]);
    assert_eq!(frame.data, expected.data);
    let PreparedLayer::Rows { spans, rgba } = layer else {
        panic!("sparse overlay should use painted rows");
    };
    assert_eq!(spans.len(), 2);
    assert_eq!(rgba.len(), 3 * 4);
}

#[test]
fn webvtt_and_ffmpeg_distinguish_ntsc_from_its_six_decimal_approximation() {
    let ntsc = FrameRate::from_fps(30_000.0 / 1001.0);
    let decimal = FrameRate::from_fps(29.970030);
    assert_eq!(ntsc.ffmpeg_arg(), "30000/1001");
    assert_eq!(decimal.ffmpeg_arg(), "979001/32666");

    let cue = "WEBVTT\n\n00:00:01.001 --> 00:00:02.002\nCaption";
    assert_eq!(parse_subtitle_cues(cue, ntsc)[0].0, 30..60);
    assert_eq!(parse_subtitle_cues(cue, decimal)[0].0, 31..61);
}

#[test]
fn burned_subtitles_switch_on_the_cue_boundary_during_a_crossfade() {
    assert_cue_switch(25.0, 41, "00:00:01,640", "00:00:01,720");
    assert_cue_switch(23.6, 354, "00:00:15,000", "00:00:15,080");
    assert_cue_switch(23.6, 355, "00:00:15,001", "00:00:15,085");
    assert_cue_switch(30_000.0 / 1001.0, 30, "00:00:01,001", "00:00:01,060");
    // FFmpeg can represent 23.123456 exactly but reduces 23.600001 to 118/5.
    assert_cue_switch(23.123456, 361_304, "04:20:25,000", "04:20:25,080");
    assert_cue_switch(23.600001, 354, "00:00:15,000", "00:00:15,080");
}

fn assert_cue_switch(fps: f64, cut: usize, boundary: &str, end: &str) {
    let cutlist: CinemaCutList = serde_json::from_value(json!({
        "version": 1, "fps": fps, "width": 2, "height": 2, "grade": {"enabled": false},
        "burn_subtitles": true,
        "shots": [
            {"id": "a", "modality": "still", "source_path": "a.png", "frames": cut},
            {"id": "b", "modality": "still", "source_path": "b.png", "frames": 4,
             "transition": "crossfade", "transition_frames": 2}
        ]
    }))
    .unwrap();
    let source = LoadedShotSource::SinglePlate(RgbF32::zeros(2, 2));
    // The adjacent cues paint different pixels across the cut.
    let cues = parse_subtitle_cues(
        &format!("1\n00:00:00,000 --> {boundary}\nLeft\n\n2\n{boundary} --> {end}\nRight"),
        FrameRate::from_fps(cutlist.fps),
    );
    assert_eq!(cues.len(), 2);
    let pixel = |index: usize, rgba: [u8; 4]| {
        let mut data = vec![0; 16];
        data[index * 4..index * 4 + 4].copy_from_slice(&rgba);
        RgbaLayer {
            width: 2,
            height: 2,
            data,
        }
        .prepare(2, 2)
    };
    let mut overlays = PreRenderedOverlays::empty();
    overlays.subtitle_cues = vec![
        (cues[0].0.clone(), pixel(0, [255, 0, 0, 255])),
        (cues[1].0.clone(), pixel(1, [0, 255, 0, 255])),
    ];
    overlays.lower_thirds.push((
        LowerThirdSpec {
            title: "Outgoing".into(),
            subtitle: None,
            start_frame: cut - 1,
            end_frame: cut,
            accent_hex: None,
        },
        pixel(2, [0, 0, 255, 255]),
    ));
    let mut transition_tail = None;
    let mut render = |shot: &CutShot, shot_idx, local, global| {
        let arc = ShotArcModel::from_lock(None, &cutlist, shot);
        render_single_shot_frame(
            &source,
            shot,
            shot_idx,
            local,
            global,
            &cutlist,
            &arc,
            false,
            &overlays,
            &mut transition_tail,
        )
        .into_owned()
    };
    let tail = render(&cutlist.shots[0], 0, cut - 1, cut - 1);
    assert_eq!(tail.get(0, 0), [1.0, 0.0, 0.0]);
    assert_eq!(tail.get(0, 1), [0.0, 0.0, 1.0]);
    for local in 0..=2 {
        let frame = render(&cutlist.shots[1], 1, local, cut + local);
        assert_eq!(
            frame.get(0, 0),
            [0.0; 3],
            "expired cue at frame {} ({fps} fps)",
            cut + local
        );
        assert_eq!(frame.get(1, 0)[1], if local < 2 { 1.0 } else { 0.0 });
        assert_eq!(frame.get(0, 1), [0.0; 3], "expired lower third");
    }
}

#[test]
fn unique_temp_file_removes_file_on_early_error_and_drop() {
    let dir = std::env::temp_dir().join(format!(
        "tofu-cinema-temp-file-guard-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let mut created_path = None;
    let result: io::Result<()> = (|| {
        let guard = UniqueTempFile::create(&dir, "scratch", "wav")?;
        let p = guard.path().to_path_buf();
        std::fs::write(&p, b"tmp")?;
        assert!(p.exists());
        created_path = Some(p);
        Err(io::Error::other("early failure"))
    })();
    assert!(result.is_err());
    let path = created_path.expect("temp file created");
    assert!(
        !path.exists(),
        "UniqueTempFile must remove file on early return"
    );
    // Two simultaneous UniqueTempFile allocations in the same directory never collide.
    let g1 = UniqueTempFile::create(&dir, "mix", "wav").unwrap();
    let g2 = UniqueTempFile::create(&dir, "mix", "wav").unwrap();
    assert_ne!(g1.path(), g2.path());
    let p1 = g1.path().to_path_buf();
    let p2 = g2.path().to_path_buf();
    drop(g1);
    drop(g2);
    assert!(!p1.exists() && !p2.exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn frame_rate_from_fps_handles_sub_one_zero_negative_nan_and_inf_without_panicking() {
    let half = FrameRate::from_fps(0.5);
    assert_eq!((half.num, half.den), (1, 2));
    let third = FrameRate::from_fps(1.0 / 3.0);
    assert_eq!((third.num, third.den), (1, 3));
    let tiny = FrameRate::from_fps(1e-9);
    assert!(tiny.num > 0 && tiny.den > 0);
    for invalid in [0.0, -0.0, -24.0, f64::NAN, f64::NEG_INFINITY, f64::INFINITY] {
        let r = FrameRate::from_fps(invalid);
        assert!(
            r.num > 0 && r.den > 0,
            "invalid fps {invalid} produced zero component: {}/{}",
            r.num,
            r.den
        );
    }
    let ntsc = FrameRate::from_fps(30000.0 / 1001.0);
    assert_eq!((ntsc.num, ntsc.den), (30000, 1001));
    let huge = FrameRate::from_fps(1e12);
    assert!(huge.num > 0 && huge.den == 1);
}

#[test]
fn escape_ffmpeg_filter_path_prevents_quote_and_filtergraph_injection() {
    // Minimal faithful simulator of FFmpeg's two-level av_get_token unescaping:
    // pass 1 (filtergraph): splits on unescaped `,` `;` `[` `]`; pass 2 (av_opt): splits on `:`.
    fn unescape_av_token(input: &str, forbidden_unescaped: &[char]) -> Result<String, String> {
        let mut out = String::new();
        let mut chars = input.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\\' {
                let next = chars.next().ok_or("dangling backslash")?;
                out.push(next);
            } else if c == '\'' || forbidden_unescaped.contains(&c) {
                return Err(format!("unescaped delimiter {c:?} in {input:?}"));
            } else {
                out.push(c);
            }
        }
        Ok(out)
    }

    let adversarial = Path::new("/tmp/it's:a[1],movie=evil.mp4;b=c.srt");
    let escaped = escape_ffmpeg_filter_path(adversarial).expect("escape valid path");
    // Level 2 (filtergraph parse): no unescaped `'`, `,`, `;`, `[`, `]`.
    let after_level2 = unescape_av_token(&escaped, &[',', ';', '[', ']'])
        .expect("level 2 must not see unescaped filtergraph delimiters");
    // Level 1 (filter option parse): no unescaped `'`, `:`, `=`.
    let after_level1 = unescape_av_token(&after_level2, &[':', '='])
        .expect("level 1 must not see unescaped filter-option delimiters");
    assert_eq!(after_level1, adversarial.to_string_lossy());

    // Control characters (CR/LF/NUL) are rejected outright.
    assert!(escape_ffmpeg_filter_path(Path::new("/tmp/a\nb.srt")).is_err());
    assert!(escape_ffmpeg_filter_path(Path::new("/tmp/a\rb.srt")).is_err());
}

#[cfg(unix)]
mod bounded_exec_tests {
    use super::*;
    use crate::motion::cinema::bounded_command_tests::{make_temp_dir, write_script};
    use std::time::Duration;

    fn write_solid_png(path: &Path, width: u32, height: u32) {
        let img = image::RgbImage::from_pixel(width, height, image::Rgb([12, 34, 56]));
        img.save(path).expect("save png");
    }

    fn write_silent_wav(path: &Path, samples: u32) {
        let data_bytes = samples * 2;
        let mut wav = Vec::with_capacity(44 + data_bytes as usize);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_bytes).to_le_bytes());
        wav.extend_from_slice(b"WAVE");
        wav.extend_from_slice(b"fmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&48_000u32.to_le_bytes());
        wav.extend_from_slice(&96_000u32.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_bytes.to_le_bytes());
        wav.resize(44 + data_bytes as usize, 0);
        std::fs::write(path, wav).expect("write wav");
    }

    fn kill_pidfile(pidfile: &Path) {
        if let Ok(raw) = std::fs::read_to_string(pidfile) {
            let pid = raw.trim();
            if !pid.is_empty() {
                let _ = Command::new("kill").args(["-9", pid]).status();
            }
        }
    }

    fn pidfile_alive(pidfile: &Path) -> Option<(String, bool)> {
        let raw = std::fs::read_to_string(pidfile).ok()?;
        let pid = raw.trim().to_string();
        if pid.is_empty() {
            return None;
        }
        let alive = Command::new("kill")
            .args(["-0", &pid])
            .status()
            .is_ok_and(|s| s.success());
        Some((pid, alive))
    }

    #[test]
    fn probe_av_qa_times_out_hung_stub_ffprobe() {
        let dir = make_temp_dir("compositor-probe-timeout");
        let script = dir.join("ffprobe");
        let pidfile = dir.join("probe.pid");
        let mp4 = dir.join("sample.mp4");
        std::fs::write(&mp4, b"mp4!").expect("write dummy mp4");
        write_script(
            &script,
            &format!(
                "#!/bin/sh\nprintf '%s' \"$$\" > '{}'\nexec sleep 5\n",
                pidfile.display()
            ),
        );
        let script_c = script.clone();
        let mp4_c = mp4.clone();
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let handle = std::thread::spawn(move || {
            let _ = tx.send(probe_av_qa_bounded(
                Some(&script_c),
                &mp4_c,
                1.0,
                false,
                Duration::from_millis(80),
            ));
        });
        let val = match rx.recv_timeout(Duration::from_millis(1200)) {
            Ok(val) => {
                let _ = handle.join();
                val
            }
            Err(_) => {
                kill_pidfile(&pidfile);
                let _ = handle.join();
                let _ = std::fs::remove_dir_all(&dir);
                panic!("probe_av_qa did not time out hung stub ffprobe promptly");
            }
        };
        assert_eq!(val["ok"], json!(false), "val={val}");
        assert_eq!(val["probed"], json!(false), "val={val}");
        assert_eq!(val["timed_out"], json!(true), "val={val}");
        if let Some((pid, alive)) = pidfile_alive(&pidfile) {
            if alive {
                kill_pidfile(&pidfile);
            }
            assert!(!alive, "hung ffprobe pid {pid} survived timeout");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn render_cutlist_video_handles_simultaneous_stdin_and_stderr_without_deadlock() {
        let dir = make_temp_dir("compositor-cutlist-deadlock");
        let plate = dir.join("plate.png");
        let script = dir.join("ffmpeg");
        let pidfile = dir.join("ffmpeg.pid");
        let lenfile = dir.join("stdin.len");
        let out_mp4 = dir.join("out.mp4");
        write_solid_png(&plate, 160, 160);
        write_script(
        &script,
        &format!(
            "#!/bin/sh\nprintf '%s' \"$$\" > '{}'\n(dd if=/dev/zero bs=4096 count=72 2>/dev/null) >&2\nwc -c > '{}'\nprintf 'fake' > '{}'\n",
            pidfile.display(),
            lenfile.display(),
            out_mp4.display()
        ),
    );
        let cutlist: CinemaCutList = serde_json::from_value(json!({
            "version": 1,
            "width": 160,
            "height": 160,
            "fps": 24.0,
            "grade": {"enabled": false},
            "shots": [{"id": "s1", "modality": "still", "source_path": "plate.png", "frames": 4}]
        }))
        .expect("cutlist");
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let script_c = script.clone();
        let dir_c = dir.clone();
        let out_c = out_mp4.clone();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(render_cutlist_video(
                &script_c,
                &cutlist,
                &BTreeMap::new(),
                &dir_c,
                &out_c,
                None,
                18,
            ));
        });
        let res = match rx.recv_timeout(Duration::from_millis(4000)) {
            Ok(res) => {
                let _ = handle.join();
                res
            }
            Err(_) => {
                kill_pidfile(&pidfile);
                let _ = handle.join();
                let _ = std::fs::remove_dir_all(&dir);
                panic!("render_cutlist_video deadlocked on simultaneous stdin and stderr");
            }
        };
        if let Err(ref err) = res {
            assert!(
                err.to_string().contains("post-render av_qa failed"),
                "unexpected render_cutlist_video error: {err}"
            );
        }
        let received = std::fs::read_to_string(&lenfile)
            .expect("stdin len file")
            .trim()
            .parse::<usize>()
            .expect("parse stdin len");
        assert_eq!(received, 160 * 160 * 3 * 4);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn render_cutlist_video_broken_pipe_includes_ffmpeg_stderr() {
        let dir = make_temp_dir("compositor-cutlist-broken-pipe");
        let plate = dir.join("plate.png");
        let script = dir.join("ffmpeg");
        let out_mp4 = dir.join("out.mp4");
        write_solid_png(&plate, 160, 160);
        write_script(
            &script,
            "#!/bin/sh\necho 'synthetic-codec-failure' >&2\nexit 1\n",
        );
        let cutlist: CinemaCutList = serde_json::from_value(json!({
            "version": 1,
            "width": 160,
            "height": 160,
            "fps": 24.0,
            "grade": {"enabled": false},
            "shots": [{"id": "s1", "modality": "still", "source_path": "plate.png", "frames": 4}]
        }))
        .expect("cutlist");
        let err = render_cutlist_video(
            &script,
            &cutlist,
            &BTreeMap::new(),
            &dir,
            &out_mp4,
            None,
            18,
        )
        .expect_err("early-exiting ffmpeg must fail");
        assert!(
            err.to_string().contains("synthetic-codec-failure"),
            "expected stderr in error, got: {err}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn render_cutlist_video_early_error_cleans_up_temp_mix_and_child() {
        let dir = make_temp_dir("compositor-cutlist-early-err");
        let plate = dir.join("plate.png");
        let wav = dir.join("narr.wav");
        let script = dir.join("ffmpeg");
        let pidfile = dir.join("ffmpeg.pid");
        let out_mp4 = dir.join("out.mp4");
        write_solid_png(&plate, 2, 2);
        write_silent_wav(&wav, 4800);
        write_script(
            &script,
            &format!(
                "#!/bin/sh\nprintf '%s' \"$$\" > '{}'\nexec sleep 5\n",
                pidfile.display()
            ),
        );
        let cutlist: CinemaCutList = serde_json::from_value(json!({
            "version": 1,
            "width": 2,
            "height": 2,
            "fps": 24.0,
            "grade": {"enabled": false},
            "narration_path": "narr.wav",
            "shots": [
                {"id": "s1", "modality": "still", "source_path": "plate.png", "frames": 1},
                {"id": "s2", "modality": "still", "source_path": "missing.png", "frames": 1}
            ]
        }))
        .expect("cutlist");
        let err = render_cutlist_video(
            &script,
            &cutlist,
            &BTreeMap::new(),
            &dir,
            &out_mp4,
            None,
            18,
        )
        .expect_err("missing second shot must fail");
        let err_msg = err.to_string();
        assert!(
            err_msg.contains("cannot open image")
                || err_msg.contains("No such file")
                || err_msg.contains("missing.png")
                || err.kind() == io::ErrorKind::NotFound,
            "unexpected error: {err}"
        );
        let leaked_tmp = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .any(|e| e.file_name().to_string_lossy().contains(".tmp."));
        let child_status = pidfile_alive(&pidfile);
        if matches!(child_status, Some((_, true))) {
            kill_pidfile(&pidfile);
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!leaked_tmp, "temp mix wav leaked on early error");
        if let Some((pid, alive)) = child_status {
            assert!(!alive, "ffmpeg child pid {pid} leaked on early error");
        }
    }

    #[test]
    fn mux_av_video_spawn_error_removes_temp_mix() {
        let dir = make_temp_dir("compositor-mux-spawn-err");
        let video = dir.join("in.mp4");
        let wav = dir.join("narr.wav");
        let out_mp4 = dir.join("out.mp4");
        let missing_ffmpeg = dir.join("no-such-ffmpeg");
        std::fs::write(&video, b"mp4!").expect("write dummy video");
        write_silent_wav(&wav, 4800);
        let err = mux_av_video(
            &missing_ffmpeg,
            None,
            &video,
            None,
            Some(&wav),
            None,
            -12.0,
            -10.0,
            None,
            false,
            &out_mp4,
            &dir,
        )
        .expect_err("missing ffmpeg must fail");
        assert_eq!(err.kind(), io::ErrorKind::NotFound, "err={err}");
        let leaked_tmp = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .any(|e| e.file_name().to_string_lossy().contains(".tmp."));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!leaked_tmp, "mux temp mix wav leaked on spawn error");
    }

    #[test]
    fn probe_av_qa_caps_oversized_stdout_and_stderr() {
        let dir = make_temp_dir("compositor-probe-caps");
        let mp4 = dir.join("sample.mp4");
        std::fs::write(&mp4, b"mp4!").expect("write dummy mp4");

        let big_stdout = dir.join("ffprobe-stdout");
        write_script(
            &big_stdout,
            "#!/bin/sh\ndd if=/dev/zero bs=4096 count=140 2>/dev/null\n",
        );
        let out_val =
            probe_av_qa_bounded(Some(&big_stdout), &mp4, 1.0, false, Duration::from_secs(5));
        assert_eq!(out_val["ok"], json!(false), "out_val={out_val}");
        assert!(
            out_val["error"]
                .as_str()
                .is_some_and(|msg| msg.contains("byte limit")),
            "out_val={out_val}"
        );

        let big_stderr = dir.join("ffprobe-stderr");
        write_script(
            &big_stderr,
            "#!/bin/sh\n(dd if=/dev/zero bs=4096 count=140 2>/dev/null) >&2\nexit 1\n",
        );
        let err_val =
            probe_av_qa_bounded(Some(&big_stderr), &mp4, 1.0, false, Duration::from_secs(5));
        assert_eq!(err_val["ok"], json!(false), "err_val={err_val}");
        assert!(
            err_val["error"]
                .as_str()
                .is_some_and(|msg| msg.ends_with("[truncated]")),
            "err_val={err_val}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
