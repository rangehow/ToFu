use super::*;

#[test]
fn stft_reuses_one_buffer_across_complete_windows() {
    let mut samples = [0.0; 17];
    samples[4] = 1.0;
    samples[12] = 0.5;
    let mut storage = None;
    let mut dc = Vec::new();
    for_each_spectrum(&samples, 8, 4, |bins| {
        assert_eq!(bins.len(), 5);
        assert_eq!(bins.as_ptr(), *storage.get_or_insert(bins.as_ptr()));
        dc.push(bins[0].norm());
    });
    assert_eq!(dc, [1.0, 0.0, 0.5]);
}

#[test]
fn impulse_analysis_preserves_onset_times_and_flat_spectrum() {
    let mut audio = AudioBuffer::new(16000, 1, 8192);
    audio.samples[2048] = 1.0;
    audio.samples[6144] = 0.5;
    // Each impulse first enters the Hann window 768 samples before its peak.
    assert_eq!(
        detect_onsets_s(&audio.samples, audio.sample_rate),
        [0.08, 0.336]
    );
    let pick = analyze_audio_buffer(&audio, AudioAnalyzeMode::Pick, None, 24.0, None);
    let profile = &pick["per_second"][0];
    assert_eq!(profile["onsets"], 2);
    // Equal energy across all 1024 non-DC bins, from 7.8125 Hz to 8 kHz.
    assert_eq!(profile["centroid_hz"], 4004.0);
    assert_eq!(profile["flatness"], 1.0);
    assert_eq!(profile["hf_gt_6khz_ratio"], 0.251);
}

#[test]
fn only_reports_that_use_onsets_scan_the_track_for_them() {
    use AudioAnalyzeMode::*;

    let mut audio = AudioBuffer::new(8000, 1, 4096);
    audio.samples[2048] = 1.0;
    for (mode, passes) in [(Arc, 0), (Notes, 0), (Pick, 1), (Strokes, 1), (Cuts, 1)] {
        ONSET_PASSES.set(0);
        let report = analyze_audio_buffer(&audio, mode, Some(&[0.25]), 24.0, Some(0.25));
        assert_eq!(ONSET_PASSES.get(), passes, "{}", report["mode"]);
    }
}

#[test]
fn render_score_to_file_rejects_path_traversal_bus_names() {
    let root =
        std::env::temp_dir().join(format!("tofu-score-bus-validation-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let stems_dir = root.join("stems");
    let out_wav = root.join("master.wav");

    for bad_bus in ["../escape", "a/b", "a\\b", "..", ".", "", "bus\0x"] {
        let spec = ScoreSpec {
            contract_version: SCORE_CONTRACT_VERSION.to_string(),
            sample_rate: 16_000,
            duration_s: 0.25,
            target_lufs: -14.0,
            true_peak_db: -1.0,
            soft_clip_drive: 1.0,
            reverb_decay_s: 0.5,
            bpm_ramp: Vec::new(),
            buses: Vec::new(),
            events: vec![ScoreEvent::SubDrone {
                bus: bad_bus.to_string(),
                start_s: 0.0,
                end_s: 0.1,
                freq_hz: 60.0,
                gain_db: -12.0,
                fade_s: 0.02,
            }],
            cut_timestamps_s: Vec::new(),
            fps: 24.0,
            title_drop_s: None,
        };
        let err = render_score_to_file(&spec, &root, &out_wav, Some(&stems_dir), None)
            .expect_err(&format!("unsafe bus name {bad_bus:?} must fail"));
        assert_eq!(
            err.kind(),
            io::ErrorKind::InvalidInput,
            "bus={bad_bus:?} err={err}"
        );
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(all(test, unix))]
mod score_subprocess_tests {
    use super::*;
    use crate::motion::cinema::bounded_command_tests::write_script;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::thread;

    static TEST_SEQ: AtomicUsize = AtomicUsize::new(0);

    fn make_test_root(tag: &str) -> PathBuf {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "tofu-score-subproc-{tag}-{}-{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create test root");
        dir
    }

    fn run_with_watchdog<T: Send + 'static>(
        pidfile: &Path,
        label: &str,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> T {
        let (tx, rx) = mpsc::sync_channel(1);
        let handle = thread::spawn(move || {
            let _ = tx.send(f());
        });
        match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(val) => {
                let _ = handle.join();
                val
            }
            Err(_) => {
                if let Ok(raw) = std::fs::read_to_string(pidfile) {
                    let pid = raw.trim();
                    if !pid.is_empty() {
                        let _ = Command::new("kill").args(["-9", pid]).status();
                    }
                }
                drop(handle);
                panic!("{label} did not finish within watchdog");
            }
        }
    }

    #[test]
    fn load_audio_file_times_out_hanging_ffmpeg() {
        let root = make_test_root("load-hang");
        let stub = root.join("ffmpeg");
        let pidfile = root.join("ff.pid");
        let input = root.join("clip.mp3");
        std::fs::write(&input, b"fake").expect("write dummy input");
        write_script(
            &stub,
            &format!(
                "#!/bin/sh\nprintf '%s' \"$$\" > '{}'\nexec sleep 30\n",
                pidfile.display()
            ),
        );
        let input_c = input.clone();
        let stub_c = stub.clone();
        let err = run_with_watchdog(&pidfile, "load_audio_file", move || {
            load_audio_file_bounded(
                &input_c,
                Some(&stub_c),
                Some(48000),
                Duration::from_millis(80),
                1024,
                1024,
            )
        })
        .expect_err("hanging ffmpeg must time out");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut, "err={err}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn load_audio_file_rejects_truncated_pcm_stdout() {
        let root = make_test_root("load-trunc");
        let stub = root.join("ffmpeg");
        let input = root.join("clip.mp3");
        std::fs::write(&input, b"fake").expect("write dummy input");
        write_script(
            &stub,
            "#!/bin/sh\ndd if=/dev/zero bs=256 count=1 2>/dev/null\n",
        );
        let err = load_audio_file_bounded(
            &input,
            Some(&stub),
            Some(48000),
            Duration::from_secs(2),
            64,
            1024,
        )
        .expect_err("oversized PCM stdout must fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData, "err={err}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn run_iterative_loudnorm_times_out_hanging_probe_and_apply() {
        let root = make_test_root("loudnorm-hang");
        let wav = root.join("master.wav");
        std::fs::write(&wav, b"RIFF").expect("write dummy wav");

        let probe_stub = root.join("ff-probe-hang");
        let probe_pid = root.join("probe.pid");
        write_script(
            &probe_stub,
            &format!(
                "#!/bin/sh\nprintf '%s' \"$$\" > '{}'\nexec sleep 30\n",
                probe_pid.display()
            ),
        );
        let wav_c = wav.clone();
        let stub_c = probe_stub.clone();
        let err = run_with_watchdog(&probe_pid, "loudnorm probe", move || {
            run_iterative_loudnorm_bounded(
                &stub_c,
                &wav_c,
                -14.0,
                -1.0,
                Duration::from_millis(80),
                Duration::from_secs(2),
                4096,
            )
        })
        .expect_err("hanging loudnorm probe must time out");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut, "err={err}");

        let apply_stub = root.join("ff-apply-hang");
        let apply_pid = root.join("apply.pid");
        write_script(
            &apply_stub,
            &format!(
                "#!/bin/sh\ncase \"$*\" in\n  *print_format=json*)\n    printf '{{\"input_i\":\"-20.0\",\"input_tp\":\"-2.0\",\"input_lra\":\"5.0\",\"input_thresh\":\"-30.0\",\"target_offset\":\"0.0\"}}\\n' >&2\n    exit 0\n    ;;\n  *)\n    printf '%s' \"$$\" > '{}'\n    exec sleep 30\n    ;;\nesac\n",
                apply_pid.display(),
            ),
        );
        let wav_c = wav.clone();
        let stub_c = apply_stub.clone();
        let err = run_with_watchdog(&apply_pid, "loudnorm apply", move || {
            run_iterative_loudnorm_bounded(
                &stub_c,
                &wav_c,
                -14.0,
                -1.0,
                Duration::from_secs(2),
                Duration::from_millis(80),
                4096,
            )
        })
        .expect_err("hanging loudnorm apply must time out");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut, "err={err}");
        let leaked_tmp = std::fs::read_dir(&root)
            .unwrap()
            .filter_map(Result::ok)
            .any(|e| e.file_name().to_string_lossy().contains(".tmp."));
        assert!(!leaked_tmp, "loudnorm tmp file leaked on apply timeout");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn run_iterative_loudnorm_rejects_truncated_probe_stderr_and_passes_quiet_flags() {
        let root = make_test_root("loudnorm-trunc");
        let wav = root.join("master.wav");
        let args_log = root.join("args.txt");
        let stub = root.join("ff-chatty");
        std::fs::write(&wav, b"RIFF").expect("write dummy wav");
        write_script(
            &stub,
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" > '{}'\ndd if=/dev/zero bs=256 count=1 2>/dev/null | tr '\\0' 'x' >&2\nprintf '{{\"input_i\":\"-14.0\",\"input_tp\":\"-1.0\",\"input_lra\":\"5.0\",\"input_thresh\":\"-24.0\",\"target_offset\":\"0.0\"}}\\n' >&2\n",
                args_log.display()
            ),
        );
        let err = run_iterative_loudnorm_bounded(
            &stub,
            &wav,
            -14.0,
            -1.0,
            Duration::from_secs(2),
            Duration::from_secs(2),
            64,
        )
        .expect_err("truncated loudnorm probe stderr must fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData, "err={err}");
        let args = std::fs::read_to_string(&args_log).expect("read probe args");
        assert!(args.contains("-hide_banner"), "args={args}");
        assert!(args.contains("-nostats"), "args={args}");
        let _ = std::fs::remove_dir_all(&root);
    }
}
