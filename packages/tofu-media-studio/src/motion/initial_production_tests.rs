use super::*;
use std::os::unix::process::ExitStatusExt;
use std::process::ExitStatus;
use std::time::{SystemTime, UNIX_EPOCH};

const SRT: &str = "1\n00:00:01,000 --> 00:00:07,000\nFirst <card>.\n\n2\n00:00:07,000 --> 00:00:13,000\nSecond card.\n";

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "tofu-motion-initial-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir(&root).unwrap();
        Self(root)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if self.0.exists() {
            fs::remove_dir_all(&self.0).expect("cleanup scratch dir");
        }
    }
}

fn spec() -> InitialVideoSpec {
    InitialVideoSpec {
        srt: SRT.into(),
        width: 1080,
        height: 1440,
        quality: "standard".into(),
    }
}

fn render(job: &InitialVideoAcceptance) -> InitialVideoRender<'_> {
    InitialVideoRender {
        workdir: &job.workdir,
        tenant_id: 11,
        owner_user_id: 23,
        hyperframes: Path::new("hyperframes"),
        ffmpeg: Path::new("ffmpeg"),
        ffprobe: Path::new("ffprobe"),
    }
}

fn mock_codec(command: &mut Command) -> io::Result<Output> {
    mock_codec_with_ink(command, true)
}

fn mock_codec_with_ink(command: &mut Command, visible: bool) -> io::Result<Output> {
    let mut stdout = Vec::new();
    let out = Path::new(command.get_args().last().unwrap());
    match command.get_program().to_str().unwrap() {
        "hyperframes" => {
            let html = fs::read_to_string(command.get_current_dir().unwrap().join("index.html"))?;
            assert!(!html.contains("<card>"));
            assert!(command
                .get_current_dir()
                .unwrap()
                .join("assets")
                .join(GSAP_NAME)
                .is_file());
            write_new(out, b"mock scene video")?;
        }
        "ffmpeg" => {
            if command.get_args().any(|arg| arg == "rawvideo") {
                let mut frame = vec![32; 1080 * 1440];
                if visible && out.ends_with("subtitle-candidate.gray") {
                    frame[800 * 1080 + 540] = 96;
                }
                write_new(out, &frame)?;
            } else if command.get_args().any(|arg| arg == "ass=subtitles.ass") {
                assert!(command.get_args().any(|arg| arg == "-an"));
                let ass =
                    fs::read_to_string(command.get_current_dir().unwrap().join("subtitles.ass"))?;
                assert!(ass.contains("Second card."));
                write_new(out, b"mock burned video")?;
            } else {
                assert!(command.get_args().any(|arg| arg == "-filter_complex"));
                write_new(out, b"mock combined video")?;
            }
        }
        "ffprobe" => {
            require_file(out)?;
            let duration = if out.ends_with("final_silent.mp4") || out.ends_with("final.mp4") {
                "12.000"
            } else {
                "6.000"
            };
            stdout = serde_json::to_vec(&json!({
                "streams":[{"codec_type":"video","codec_name":"h264","width":1080,"height":1440,
                    "avg_frame_rate":"30/1","r_frame_rate":"30/1","duration":duration}],
                "format":{"duration":duration}
            }))?;
        }
        _ => panic!("unexpected subprocess {command:?}"),
    }
    Ok(Output {
        status: ExitStatus::from_raw(0),
        stdout,
        stderr: Vec::new(),
    })
}

#[test]
fn unburned_request_keeps_legacy_encoding_and_task_namespace_is_exact() {
    #[derive(Serialize)]
    struct OriginalRequest {
        version: u64,
        tenant_id: u64,
        owner_user_id: u64,
        spec: InitialVideoSpec,
    }
    let root = Scratch::new();
    let original = serde_json::to_vec(&OriginalRequest {
        version: 1,
        tenant_id: 11,
        owner_user_id: 23,
        spec: spec(),
    })
    .unwrap();
    let existing = accept_initial_video(&root.0, 11, 23, &spec()).unwrap();
    let expected = format!("{INITIAL_TASK_PREFIX}{:x}", Sha256::digest(&original));
    assert_eq!(existing.task_id, expected);
    assert_eq!(fs::read(existing.workdir.join(REQUEST)).unwrap(), original);
    let again = accept_initial_video_with_subtitles(&root.0, 11, 23, &spec(), false).unwrap();
    assert_eq!(again.task_id, expected);
    assert!(again.deduped);
    assert!(is_initial_task_id(&expected));
    let lowercase = "a".repeat(64);
    assert!(is_initial_task_id(&format!(
        "{INITIAL_TASK_PREFIX}{lowercase}"
    )));
    for invalid in [
        lowercase.clone(),
        format!("{INITIAL_TASK_PREFIX}{}", "a".repeat(63)),
        format!("{INITIAL_TASK_PREFIX}{}", "a".repeat(65)),
        format!("{INITIAL_TASK_PREFIX}{}", "A".repeat(64)),
        format!("{INITIAL_TASK_PREFIX}{}g", "a".repeat(63)),
        format!("{INITIAL_TASK_PREFIX}{}é", "a".repeat(62)),
        format!("{INITIAL_TASK_PREFIX}/{}", "a".repeat(63)),
    ] {
        assert!(!is_initial_task_id(&invalid), "{invalid}");
    }
}

#[test]
fn burns_verified_subtitles_and_publishes_the_style_beside_the_silent_master() {
    let root = Scratch::new();
    let plain = accept_initial_video(&root.0, 11, 23, &spec()).unwrap();
    let accepted = accept_initial_video_with_subtitles(&root.0, 11, 23, &spec(), true).unwrap();
    assert_ne!(plain.task_id, accepted.task_id);
    let recovered = accept_initial_video_with_subtitles(&root.0, 11, 23, &spec(), true).unwrap();
    assert!(recovered.deduped && !recovered.terminal);
    let result =
        render_initial_video(&render(&recovered), &mut mock_codec, || false, || true).unwrap();
    assert_eq!(fs::read(result.path).unwrap(), b"mock burned video");
    assert_eq!(
        fs::read(recovered.workdir.join("final_silent.mp4")).unwrap(),
        b"mock combined video"
    );
    let style: Value =
        serde_json::from_slice(&fs::read(recovered.workdir.join("subtitle_style.json")).unwrap())
            .unwrap();
    let default = subtitle::style_geometry(1080, 1440, "", "");
    assert_eq!(
        subtitle::apply_style_overrides(&default, &style["overrides"]).unwrap(),
        default
    );
    assert_eq!(
        job_manifest(&recovered.workdir, 11, 23).unwrap()["burn_in"],
        true
    );
    super::super::subtitle_revision::admit_subtitle_revision(&recovered.workdir, 23, &json!({}))
        .unwrap();
}

#[test]
fn invisible_burn_in_keeps_the_movie_and_style_unpublished() {
    let root = Scratch::new();
    let accepted = accept_initial_video_with_subtitles(&root.0, 11, 23, &spec(), true).unwrap();
    let error = render_initial_video(
        &render(&accepted),
        &mut |command| mock_codec_with_ink(command, false),
        || false,
        || panic!("verified captions are required for publication"),
    )
    .unwrap_err();
    assert!(
        error.to_string().contains("subtitle cue did not render"),
        "{error}"
    );
    assert_eq!(
        job_manifest(&accepted.workdir, 11, 23).unwrap()["state"],
        "failed"
    );
    for file in ["final.mp4", "final_silent.mp4", "subtitle_style.json"] {
        assert!(!accepted.workdir.join(file).exists());
    }
}

#[test]
fn failed_and_cancelled_attempts_keep_their_receipts_and_allow_fresh_retry() {
    let root = Scratch::new();
    let original = spec();
    let accept = || accept_initial_video(&root.0, 11, 23, &original).unwrap();
    let failed = accept();
    render_initial_video(
        &render(&failed),
        &mut |_| Err(io::Error::other("codec fixture failed")),
        || false,
        || true,
    )
    .unwrap_err();
    let failed_receipt = fs::read(failed.workdir.join(MANIFEST)).unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&failed_receipt).unwrap()["state"],
        "failed"
    );

    let (one, two) = std::thread::scope(|scope| {
        let competing = scope.spawn(accept);
        (accept(), competing.join().unwrap())
    });
    assert_eq!(one.task_id, two.task_id);
    assert_ne!(one.deduped, two.deduped);
    assert!(!one.terminal && !two.terminal);
    assert_ne!(one.task_id, failed.task_id);
    assert_eq!(
        job_manifest(&one.workdir, 11, 23).unwrap()["initial_attempt"],
        1
    );
    assert_eq!(
        job_manifest(&one.workdir, 11, 23).unwrap()["initial_request_task_id"],
        failed.task_id
    );
    let cancelled = render_initial_video(
        &render(&one),
        &mut |_| panic!("cancelled retry must skip the codec"),
        || true,
        || panic!("cancelled retry cannot publish"),
    )
    .unwrap_err();
    assert_eq!(cancelled.kind(), io::ErrorKind::Interrupted);
    let aborted_receipt = fs::read(one.workdir.join(MANIFEST)).unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&aborted_receipt).unwrap()["state"],
        "aborted"
    );

    let third = accept();
    assert_ne!(third.task_id, one.task_id);
    assert_ne!(third.task_id, failed.task_id);
    assert!(!third.deduped && !third.terminal);
    assert_eq!(
        job_manifest(&third.workdir, 11, 23).unwrap()["initial_attempt"],
        2
    );
    assert_eq!(
        job_manifest(&third.workdir, 11, 23).unwrap()["initial_request_task_id"],
        failed.task_id
    );
    // A fresh invocation recovers the current queued attempt from durable files.
    let reopened_root = root.0.canonicalize().unwrap();
    let recovered = accept_initial_video(&reopened_root, 11, 23, &original).unwrap();
    assert!(recovered.deduped && !recovered.terminal);
    assert_eq!(recovered.task_id, third.task_id);
    render_initial_video(&render(&recovered), &mut mock_codec, || false, || true).unwrap();
    let settled = accept();
    assert!(settled.deduped && settled.terminal);
    assert_eq!(settled.task_id, third.task_id);
    assert_eq!(
        fs::read(failed.workdir.join(MANIFEST)).unwrap(),
        failed_receipt
    );
    assert_eq!(
        fs::read(one.workdir.join(MANIFEST)).unwrap(),
        aborted_receipt
    );
}

#[test]
fn concurrent_admission_assigns_one_owned_job_and_rejects_invalid_input() {
    let root = Scratch::new();
    let original = spec();
    let accept = || accept_initial_video(&root.0, 11, 23, &original).unwrap();
    let (one, two) = std::thread::scope(|scope| {
        let first = scope.spawn(accept);
        (accept(), first.join().unwrap())
    });
    assert_eq!(one.task_id, two.task_id);
    assert_ne!(one.deduped, two.deduped);
    assert_eq!(
        job_manifest(&one.workdir, 11, 23).unwrap()["state"],
        "queued"
    );
    assert_eq!(
        job_manifest(&one.workdir, 12, 23).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
    assert_ne!(
        accept_initial_video(&root.0, 12, 23, &original)
            .unwrap()
            .task_id,
        one.task_id
    );
    assert_ne!(
        accept_initial_video(&root.0, 11, 24, &original)
            .unwrap()
            .task_id,
        one.task_id
    );
    let mut malformed = spec();
    malformed.srt.push_str("\n\n3\nnot a timestamp\ninvalid");
    assert_eq!(
        accept_initial_video(&root.0, 11, 23, &malformed)
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );
}

#[test]
fn abandoned_attempt_resumes_same_id_and_publishes_verified_movie_once() {
    let root = Scratch::new();
    let job = accept_initial_video(&root.0, 11, 23, &spec()).unwrap();
    let held = lock(&job.workdir.join(".initial-worker.lock"), true).unwrap();
    let mut manifest = job_manifest(&job.workdir, 11, 23).unwrap();
    manifest["state"] = json!("running");
    replace_manifest(&job.workdir, &manifest).unwrap();
    let stage = directory(&job.workdir, STAGE).unwrap();
    write_new(&stage.join("interrupted-render"), b"partial").unwrap();
    let error = render_initial_video(
        &render(&job),
        &mut |_| panic!("active job started twice"),
        || false,
        || true,
    )
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
    drop(held);

    let retry = accept_initial_video(&root.0, 11, 23, &spec()).unwrap();
    assert!(retry.deduped && !retry.terminal);
    assert_eq!(retry.task_id, job.task_id);
    let result = render_initial_video(&render(&retry), &mut mock_codec, || false, || true).unwrap();
    assert_eq!(result.path, retry.workdir.join("final.mp4"));
    assert_eq!(result.duration, 12.0);
    assert_eq!(result.scenes, 2);
    assert_eq!(fs::read(&result.path).unwrap(), b"mock combined video");
    assert!(fs::read_to_string(retry.workdir.join("final.srt"))
        .unwrap()
        .contains("00:00:00,000"));
    assert!(!stage.exists());
    assert!(!scene_publication::is_pending(&retry.workdir).unwrap());
    assert_eq!(
        job_manifest(&retry.workdir, 11, 23).unwrap()["state"],
        "done"
    );
    let done = accept_initial_video(&root.0, 11, 23, &spec()).unwrap();
    assert!(done.deduped && done.terminal);
    assert_eq!(done.task_id, job.task_id);
    assert_eq!(
        render_initial_video(
            &render(&done),
            &mut |_| panic!("completed film re-rendered"),
            || false,
            || true
        )
        .unwrap()
        .path,
        result.path
    );
}

#[test]
fn render_failure_and_denied_commit_never_expose_a_finished_film() {
    let root = Scratch::new();
    let failed = accept_initial_video(&root.0, 11, 23, &spec()).unwrap();
    let mut failure = |_: &mut Command| Err(io::Error::other("codec fixture failed"));
    let retry_err =
        render_initial_video(&render(&failed), &mut failure, || false, || true).unwrap_err();
    assert_eq!(retry_err.kind(), io::ErrorKind::Other);
    assert!(
        retry_err.to_string().contains("codec fixture failed"),
        "{retry_err}"
    );
    assert_eq!(
        job_manifest(&failed.workdir, 11, 23).unwrap()["state"],
        "failed"
    );
    assert!(!failed.workdir.join("final.mp4").exists());
    assert!(!failed.workdir.join(STAGE).exists());

    let mut another = spec();
    another.quality = "draft".into();
    let aborted = accept_initial_video(&root.0, 11, 23, &another).unwrap();
    let error =
        render_initial_video(&render(&aborted), &mut mock_codec, || false, || false).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::Interrupted);
    assert_eq!(
        job_manifest(&aborted.workdir, 11, 23).unwrap()["state"],
        "aborted"
    );
    assert!(!aborted.workdir.join("final.mp4").exists());
    assert!(!aborted.workdir.join(STAGE).exists());
}

#[test]
fn durable_publication_recovers_without_rendering_again() {
    let root = Scratch::new();
    let job = accept_initial_video(&root.0, 11, 23, &spec()).unwrap();
    let destination = job.workdir.join("scenes/scene-002");
    let obstructed = job.workdir.join("obstructed-scene");
    let result = render_initial_video(
        &render(&job),
        &mut mock_codec,
        || false,
        || {
            fs::rename(&destination, &obstructed).unwrap();
            true
        },
    );
    let pub_err = result.unwrap_err();
    assert_eq!(pub_err.kind(), io::ErrorKind::NotFound);
    assert!(scene_publication::is_pending(&job.workdir).unwrap());
    assert_eq!(
        job_manifest(&job.workdir, 11, 23).unwrap()["state"],
        "running"
    );
    assert!(!job.workdir.join("final.mp4").exists());

    fs::rename(&obstructed, &destination).unwrap();
    let retry = accept_initial_video(&root.0, 11, 23, &spec()).unwrap();
    assert_eq!(retry.task_id, job.task_id);
    let result = render_initial_video(
        &render(&retry),
        &mut |_| panic!("durable publication unexpectedly rendered"),
        || false,
        || panic!("durable publication is already committed"),
    )
    .unwrap();
    assert_eq!(fs::read(result.path).unwrap(), b"mock combined video");
    assert!(!scene_publication::is_pending(&job.workdir).unwrap());
    assert_eq!(job_manifest(&job.workdir, 11, 23).unwrap()["state"], "done");
}

#[test]
fn completed_motion_artifacts_are_scoped_and_snapshotted_before_render() {
    let root = Scratch::new();
    let source = accept_initial_video(&root.0, 11, 23, &spec()).unwrap();
    render_initial_video(&render(&source), &mut mock_codec, || false, || true).unwrap();
    let mut options = spec();
    options.srt.clear();
    let relative = Path::new("motion_video/jobs")
        .join(&source.task_id)
        .join("final.srt");
    let from_srt = |tenant, owner, path: &Path| {
        accept_initial_video_from_artifact(
            &root.0,
            tenant,
            owner,
            &options,
            false,
            InitialVideoArtifact::Subtitles(path),
        )
    };
    let saved_subtitles = from_srt(11, 23, &relative).unwrap();
    let source_srt = source.workdir.join("final.srt");
    assert_eq!(
        from_srt(11, 23, &source_srt).unwrap().task_id,
        saved_subtitles.task_id
    );
    for (tenant, owner) in [(10, 23), (11, 22)] {
        assert_eq!(
            from_srt(tenant, owner, &relative).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
    }
    for rejected in [
        source
            .workdir
            .join("../")
            .join(&source.task_id)
            .join("final.srt"),
        source.workdir.join("transcription.srt"),
        root.0.join("outside.srt"),
    ] {
        assert_eq!(
            from_srt(11, 23, &rejected).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
    }

    let source_scenes = source.workdir.join("scenes.json");
    let mut storyboard: Value = serde_json::from_slice(&fs::read(&source_scenes).unwrap()).unwrap();
    storyboard[0]["id"] = json!("chosen-opening");
    storyboard[0]["on_screen"] = json!("Stored opening caption");
    storyboard[0]["assets"] = json!([{"path":"/outside/unowned.jpg"}]);
    fs::write(&source_scenes, serde_json::to_vec(&storyboard).unwrap()).unwrap();
    let from_storyboard = |tenant, owner| {
        accept_initial_video_from_artifact(
            &root.0,
            tenant,
            owner,
            &options,
            false,
            InitialVideoArtifact::Storyboard(&source_scenes),
        )
    };
    assert_eq!(
        from_storyboard(11, 24).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
    assert_eq!(
        from_storyboard(22, 23).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
    let saved_storyboard = from_storyboard(11, 23).unwrap();
    assert_ne!(saved_storyboard.task_id, saved_subtitles.task_id);
    storyboard[0]["id"] = json!("../escape");
    fs::write(&source_scenes, serde_json::to_vec(&storyboard).unwrap()).unwrap();
    assert_eq!(
        from_storyboard(11, 23).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
    fs::write(&source_srt, SRT.replace("First <card>", "Modified caption")).unwrap();
    assert_ne!(
        from_srt(11, 23, &source_srt).unwrap().task_id,
        saved_subtitles.task_id
    );

    let redirect = root.0.join("linked-source.srt");
    fs::rename(&source_srt, &redirect).unwrap();
    std::os::unix::fs::symlink(redirect, &source_srt).unwrap();
    assert_eq!(
        from_srt(11, 23, &source_srt).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
    let moved_job = root.0.join("linked-job");
    fs::rename(&source.workdir, &moved_job).unwrap();
    std::os::unix::fs::symlink(&moved_job, &source.workdir).unwrap();
    assert_eq!(
        from_storyboard(11, 23).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );

    render_initial_video(
        &render(&saved_subtitles),
        &mut mock_codec,
        || false,
        || true,
    )
    .unwrap();
    let srt = fs::read_to_string(saved_subtitles.workdir.join("final.srt")).unwrap();
    assert!(srt.contains("First <card>"));
    assert!(!srt.contains("Modified caption"));
    render_initial_video(
        &render(&saved_storyboard),
        &mut mock_codec,
        || false,
        || true,
    )
    .unwrap();
    let html = fs::read_to_string(
        saved_storyboard
            .workdir
            .join("scenes/chosen-opening/index.html"),
    )
    .unwrap();
    assert!(html.contains("Stored opening caption"));
    let scenes = fs::read_to_string(saved_storyboard.workdir.join("scenes.json")).unwrap();
    assert!(!scenes.contains("unowned.jpg"));
}
