use super::*;
use std::ffi::OsStr;
use std::os::unix::process::ExitStatusExt;
use std::process::ExitStatus;
use std::time::{SystemTime, UNIX_EPOCH};

struct Job(PathBuf);

impl Job {
    fn new() -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path =
            std::env::temp_dir().join(format!("tofu-restyle-{}-{nonce}", std::process::id()));
        fs::create_dir(&path).unwrap();
        for (name, bytes) in [
            (
                "job.json",
                r#"{"state":"done","burn_in":true,"user_id":"1","width":640,"height":360}"#,
            ),
            ("final.mp4", "published"),
            ("final_silent.mp4", "silent"),
            (
                "final.srt",
                "1\n00:00:00,000 --> 00:00:01,500\nCaption text\n",
            ),
        ] {
            fs::write(path.join(name), bytes).unwrap();
        }
        Self(path)
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn success(stdout: Vec<u8>) -> Output {
    Output {
        status: ExitStatus::from_raw(0),
        stdout,
        stderr: Vec::new(),
    }
}

fn probe_output(audio: bool) -> Output {
    let mut streams = vec![
        json!({"codec_type":"video", "codec_name":"h264", "r_frame_rate":"30/1",
        "width":640, "height":360, "duration":"1.5"}),
    ];
    if audio {
        streams.push(json!({"codec_type":"audio", "codec_name":"aac", "duration":"1.5"}));
    }
    success(serde_json::to_vec(&json!({"streams":streams})).unwrap())
}

fn simulated_frame(command: &Command, ink_column: Option<usize>) -> io::Result<Option<Output>> {
    let args: Vec<_> = command.get_args().collect();
    if !args.contains(&OsStr::new("rawvideo")) {
        return Ok(None);
    }
    let frame_path = Path::new(args.last().unwrap());
    let mut frame = vec![32; 640 * 360];
    if frame_path.file_name() == Some(OsStr::new("subtitle-candidate.gray")) {
        if let Some(ink_column) = ink_column {
            frame[200 * 640 + ink_column] = 96;
        }
    }
    fs::write(frame_path, frame)?;
    Ok(Some(success(Vec::new())))
}

#[test]
fn stages_verified_subtitles_without_modifying_the_published_film() {
    let job = Job::new();
    for drop_audio in [false, true] {
        let candidate_dir = job.0.join(if drop_audio { ".failed" } else { ".staging" });
        let overrides = json!({"font_px":20});
        let request = SubtitleRevisionRequest {
            workdir: &job.0,
            candidate_dir: &candidate_dir,
            task_id: "film-1",
            owner_user_id: 1,
            overrides: &overrides,
            font_name: "Sans",
            ffmpeg: Path::new("render-fixture"),
            ffprobe: Path::new("probe-fixture"),
        };
        let mut seen = Vec::new();
        let mut run = |command: &mut Command| {
            seen.push(command.get_program().to_string_lossy().into_owned());
            let args: Vec<&OsStr> = command.get_args().collect();
            let output = Path::new(args.last().unwrap());
            if command.get_program() == "probe-fixture" {
                return Ok(probe_output(
                    !drop_audio || output == job.0.join("final.mp4"),
                ));
            }
            if let Some(frame) = simulated_frame(command, Some(320))? {
                return Ok(frame);
            }
            assert!(args.contains(&OsStr::new("1:a?")));
            assert!(args.contains(&OsStr::new("ass=subtitles.ass")));
            let ass = fs::read_to_string(candidate_dir.join("subtitles.ass")).unwrap();
            assert!(ass.contains("Style: Default,Sans,20,"));
            assert!(ass.contains("Caption text"));
            fs::write(output, "verified media candidate")?;
            Ok(success(Vec::new()))
        };
        let foreign = SubtitleRevisionRequest {
            owner_user_id: 2,
            ..request
        };
        assert_eq!(
            prepare_subtitle_revision(&foreign, &mut |_| panic!(
                "foreign job never reaches the codec"
            ))
            .err()
            .unwrap()
            .kind(),
            io::ErrorKind::NotFound,
        );
        let result = prepare_subtitle_revision(&request, &mut run);
        let mut expected = vec!["probe-fixture", "render-fixture", "probe-fixture"];
        if !drop_audio {
            expected.extend(["render-fixture", "render-fixture"]);
        }
        assert_eq!(seen, expected);
        assert_eq!(
            fs::read_to_string(job.0.join("final.mp4")).unwrap(),
            "published"
        );
        assert!(!job.0.join("subtitle_style.json").exists());
        if drop_audio {
            assert!(result
                .err()
                .unwrap()
                .to_string()
                .contains("missing its soundtrack"));
            assert!(!candidate_dir.exists());
        } else {
            let revision = result.unwrap();
            assert_eq!(revision.duration, 1.5);
            assert_eq!(revision.media_digest, sha256_file(&revision.media).unwrap());
            let style: Value = serde_json::from_slice(&fs::read(revision.style).unwrap()).unwrap();
            assert_eq!(style, json!({"overrides":overrides,"edit_of":"film-1"}));
        }
    }
}

#[test]
fn admitted_revision_cleans_staging_and_settles_only_a_verified_candidate() {
    let job = Job::new();
    for cancel_after_frames in [true, false] {
        let candidate_dir = job.0.join(".candidate");
        let overrides = json!({"font_px":20});
        let request = SubtitleRevisionRequest {
            workdir: &job.0,
            candidate_dir: &candidate_dir,
            task_id: "film-1",
            owner_user_id: 1,
            overrides: &overrides,
            font_name: "Sans",
            ffmpeg: Path::new("render-fixture"),
            ffprobe: Path::new("probe-fixture"),
        };
        let cancelled = std::cell::Cell::new(false);
        let mut run = |command: &mut Command| {
            let output = Path::new(command.get_args().last().unwrap());
            if command.get_program() == "probe-fixture" {
                return Ok(probe_output(true));
            }
            if let Some(frame) = simulated_frame(command, Some(320))? {
                if cancel_after_frames
                    && output.file_name() == Some(OsStr::new("subtitle-candidate.gray"))
                {
                    cancelled.set(true);
                }
                return Ok(frame);
            }
            fs::write(output, "revised film")?;
            Ok(success(Vec::new()))
        };
        let outcome = revise_subtitles(&request, &mut run, || cancelled.get());
        assert!(!candidate_dir.exists());
        if cancel_after_frames {
            assert_eq!(outcome.err().unwrap().kind(), io::ErrorKind::Interrupted);
            assert_eq!(
                fs::read_to_string(job.0.join("final.mp4")).unwrap(),
                "published"
            );
            assert!(!job.0.join("subtitle_style.json").exists());
        } else {
            let film = outcome.unwrap();
            assert_eq!(fs::read_to_string(film.media).unwrap(), "revised film");
            let style: Value = serde_json::from_slice(&fs::read(film.style).unwrap()).unwrap();
            assert_eq!(style, json!({"overrides":overrides,"edit_of":"film-1"}));
        }
    }
}

#[test]
fn restyle_uses_saved_fonts_and_refuses_a_missing_glyph_fallback() {
    let job = Job::new();
    let fonts = job.0.join("custom fonts:series;rev[2]");
    fs::create_dir(&fonts).unwrap();
    let manifest = job.0.join("job.json");
    let mut saved: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    saved["burn_in_fontsdir"] = json!(fonts);
    fs::write(&manifest, serde_json::to_vec(&saved).unwrap()).unwrap();
    let candidate_dir = job.0.join(".candidate");
    let overrides = json!({"font_px":20});
    let request = SubtitleRevisionRequest {
        workdir: &job.0,
        candidate_dir: &candidate_dir,
        task_id: "film-1",
        owner_user_id: 1,
        overrides: &overrides,
        font_name: "Sans",
        ffmpeg: Path::new("render-fixture"),
        ffprobe: Path::new("probe-fixture"),
    };
    let mut run = |command: &mut Command| {
        if command.get_program() == "probe-fixture" {
            let output = Path::new(command.get_args().last().unwrap());
            assert_eq!(output, job.0.join("final.mp4"));
            return Ok(probe_output(true));
        }
        let args: Vec<_> = command.get_args().collect();
        assert!(args.contains(&OsStr::new("ass=subtitles.ass:fontsdir=fonts")));
        assert_eq!(
            fs::canonicalize(command.get_current_dir().unwrap().join("fonts")).unwrap(),
            fs::canonicalize(&fonts).unwrap()
        );
        fs::write(
            Path::new(args.last().unwrap()),
            "rendered with missing glyphs",
        )?;
        let mut output = success(Vec::new());
        output.stderr = b"fontselect: failed to find any fallback with glyph 0x6c49".to_vec();
        Ok(output)
    };
    let error = revise_subtitles(&request, &mut run, || false)
        .err()
        .unwrap();
    assert!(error.to_string().contains("fallback font"));
    assert_eq!(
        fs::read_to_string(job.0.join("final.mp4")).unwrap(),
        "published"
    );
    assert!(!candidate_dir.exists());
    assert!(fonts.is_dir());
}

#[test]
fn an_empty_or_out_of_bounds_burn_preserves_the_published_film() {
    let job = Job::new();
    let candidate_dir = job.0.join(".candidate");
    let overrides = json!({"font_px": 20});
    let request = SubtitleRevisionRequest {
        workdir: &job.0,
        candidate_dir: &candidate_dir,
        task_id: "film-1",
        owner_user_id: 1,
        overrides: &overrides,
        font_name: "Sans",
        ffmpeg: Path::new("render-fixture"),
        ffprobe: Path::new("probe-fixture"),
    };
    for (ink, diagnostic) in [(None, "did not render"), (Some(0), "outside the safe box")] {
        let mut run = |command: &mut Command| {
            if command.get_program() == "probe-fixture" {
                return Ok(probe_output(true));
            }
            if let Some(frame) = simulated_frame(command, ink)? {
                return Ok(frame);
            }
            fs::write(
                Path::new(command.get_args().last().unwrap()),
                "candidate with defective subtitles",
            )?;
            Ok(success(Vec::new()))
        };
        let error = revise_subtitles(&request, &mut run, || false)
            .err()
            .unwrap();
        assert!(error.to_string().contains(diagnostic));
        assert_eq!(
            fs::read_to_string(job.0.join("final.mp4")).unwrap(),
            "published"
        );
        assert!(!candidate_dir.exists());
        assert!(!job.0.join("subtitle_style.json").exists());
    }
}
