use super::*;
use std::ffi::OsStr;
use std::os::unix::process::ExitStatusExt;
use std::process::ExitStatus;

struct Film(PathBuf);

impl Film {
    fn fixture() -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let job = std::env::temp_dir().join(format!("tofu-scene-{}-{nonce}", std::process::id()));
        fs::create_dir_all(job.join("scenes/scene-01/.versions")).unwrap();
        fs::create_dir_all(job.join("scenes/scene-02")).unwrap();
        for (name, contents) in [
            (
                "job.json",
                r#"{"state":"done","user_id":"1","width":640,"height":360,"narration":true}"#,
            ),
            (
                "scenes.json",
                r#"[{"id":"scene-01","start":0,"end":1.5},{"id":"scene-02","start":1.5,"end":3.0}]"#,
            ),
            ("final.mp4", "published film"),
            ("final_silent.mp4", "prior master"),
            ("scenes/scene-01/index.html", "current composition"),
            ("scenes/scene-01/scene-01.mp4", "old clip"),
            ("scenes/scene-01/.versions/1.html", "prior composition"),
            (
                "scenes/scene-01/.versions/versions.json",
                r#"[{"version":1}]"#,
            ),
            ("scenes/scene-02/index.html", "untouched composition"),
            ("scenes/scene-02/scene-02.mp4", "other clip"),
        ] {
            fs::write(job.join(name), contents).unwrap();
        }
        Self(job.canonicalize().unwrap())
    }

    fn request<'a>(&'a self, change: SceneChange<'a>) -> SceneRevisionRequest<'a> {
        SceneRevisionRequest {
            workdir: &self.0,
            owner_user_id: 1,
            scene_id: "scene-01",
            attempt_id: "attempt",
            change,
            hyperframes: Path::new("hyperframes-fixture"),
            ffmpeg: Path::new("ffmpeg-fixture"),
            ffprobe: Path::new("ffprobe-fixture"),
            subtitle_font: "Sans",
        }
    }

    fn read(&self, file: &str) -> String {
        fs::read_to_string(self.0.join(file)).unwrap()
    }
}

impl Drop for Film {
    fn drop(&mut self) {
        if self.0.exists() {
            fs::remove_dir_all(&self.0).expect("cleanup film dir");
        }
    }
}

fn codec(command: &mut Command) -> io::Result<Output> {
    let mut stdout = Vec::new();
    let output = Path::new(command.get_args().last().unwrap());
    let name = output.file_name().unwrap();
    if command.get_program() == "ffprobe-fixture" {
        let whole_film = ["master.mp4", "film.mp4", "final.mp4"]
            .iter()
            .any(|file| name == OsStr::new(file));
        let duration = if whole_film { "3.0" } else { "1.5" };
        let mut streams = vec![json!({
            "codec_type": "video", "codec_name": "h264", "width": 640, "height": 360,
            "r_frame_rate": "30/1", "duration": duration,
        })];
        if name == "film.mp4" || name == "final.mp4" {
            streams.push(json!({"codec_type":"audio","codec_name":"aac","duration":duration}));
        }
        stdout = serde_json::to_vec(&json!({"streams": streams}))?;
    } else {
        if name == "film.mp4" {
            let args: Vec<_> = command.get_args().collect();
            assert!(args.contains(&OsStr::new("1:a:0?")));
        }
        fs::write(output, format!("new {}", name.to_string_lossy()))?;
    }
    Ok(Output {
        status: ExitStatus::from_raw(0),
        stdout,
        stderr: Vec::new(),
    })
}

fn no_author(_: SceneAuthorInput<'_>) -> io::Result<String> {
    panic!("rerender and restore use the existing scene composition")
}

#[test]
fn restores_one_scene_and_publishes_the_whole_film() {
    let job = Film::fixture();
    let result = revise_scene(
        &job.request(SceneChange::Restore(1)),
        &mut codec,
        &mut no_author,
        || false,
    )
    .unwrap();
    assert_eq!(result.version, Some(1));
    assert_eq!(result.duration, 3.0);
    assert_eq!(job.read("scenes/scene-01/index.html"), "prior composition");
    assert_eq!(
        job.read("scenes/scene-01/.versions/1.html"),
        "prior composition"
    );
    assert_eq!(job.read("scenes/scene-02/scene-02.mp4"), "other clip");
    assert_eq!(job.read("final.mp4"), "new film.mp4");
    assert!(!job.0.join(".scene_publication").exists());
}

#[test]
fn failed_or_cancelled_render_preserves_the_published_scene_and_film() {
    let job = Film::fixture();
    let result = revise_scene(
        &job.request(SceneChange::Restore(1)),
        &mut |command| {
            let mut output = codec(command)?;
            if command
                .get_args()
                .last()
                .unwrap()
                .to_string_lossy()
                .ends_with("film.mp4")
                && command.get_program() == "ffmpeg-fixture"
            {
                output.status = ExitStatus::from_raw(256);
            }
            Ok(output)
        },
        &mut no_author,
        || false,
    );
    let fail_err = result.err().expect("failed film render must return error");
    assert_eq!(fail_err.kind(), io::ErrorKind::Other);
    assert_eq!(
        job.read("scenes/scene-01/index.html"),
        "current composition"
    );
    assert_eq!(job.read("scenes/scene-01/scene-01.mp4"), "old clip");
    assert_eq!(job.read("final.mp4"), "published film");

    let foreign = SceneRevisionRequest {
        owner_user_id: 2,
        ..job.request(SceneChange::Render)
    };
    let error = revise_scene(
        &foreign,
        &mut |_| panic!("foreign renderer"),
        &mut no_author,
        || false,
    )
    .err()
    .unwrap();
    assert_eq!(error.kind(), io::ErrorKind::NotFound);
    let error = revise_scene(
        &job.request(SceneChange::Render),
        &mut codec,
        &mut no_author,
        || true,
    )
    .err()
    .unwrap();
    assert_eq!(error.kind(), io::ErrorKind::Interrupted);
}

#[test]
fn rewrite_records_the_old_source_as_a_legacy_compatible_snapshot() {
    let job = Film::fixture();
    let revised = r#"<main data-composition-id="scene-01" data-duration="1.5" data-width="640" data-height="360"></main><script>window.__timelines = {}; window.__timelines["scene-01"] = {};</script>"#;
    let mut author = |input: SceneAuthorInput<'_>| {
        assert_eq!(input.scene["id"], "scene-01");
        assert_eq!(input.current_html, "current composition");
        assert_eq!(input.instruction, "Move the title");
        Ok(revised.to_owned())
    };
    let result = revise_scene(
        &job.request(SceneChange::Rewrite("Move the title")),
        &mut codec,
        &mut author,
        || false,
    )
    .unwrap();
    assert_eq!(result.version, Some(2));
    assert_eq!(job.read("scenes/scene-01/index.html"), revised);
    assert_eq!(
        job.read("scenes/scene-01/.versions/2.html"),
        "current composition"
    );
    let history: Vec<Value> =
        serde_json::from_str(&job.read("scenes/scene-01/.versions/versions.json")).unwrap();
    assert_eq!(
        history
            .iter()
            .map(|entry| &entry["version"])
            .collect::<Vec<_>>(),
        [&json!(1), &json!(2)]
    );
}

#[test]
fn refuses_to_replace_a_film_that_changed_after_rendering_started() {
    let job = Film::fixture();
    let error = revise_scene(
        &job.request(SceneChange::Restore(1)),
        &mut |command| {
            let output = codec(command)?;
            if command.get_program() == "ffmpeg-fixture"
                && command
                    .get_args()
                    .last()
                    .unwrap()
                    .to_string_lossy()
                    .ends_with("film.mp4")
            {
                fs::write(job.0.join("final.mp4"), "concurrent subtitle publication")?;
            }
            Ok(output)
        },
        &mut no_author,
        || false,
    )
    .err()
    .unwrap();
    assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(job.read("final.mp4"), "concurrent subtitle publication");
    assert_eq!(job.read("scenes/scene-01/scene-01.mp4"), "old clip");
}

#[test]
fn unchanged_scene_author_output_does_not_render_or_create_a_snapshot() {
    let film = Film::fixture();
    let mut calls = 0;
    let result = revise_scene(
        &film.request(SceneChange::Rewrite("leave the composition unchanged")),
        &mut |command| {
            calls += 1;
            assert_eq!(command.get_program(), "ffprobe-fixture");
            assert_eq!(
                command.get_args().last(),
                Some(film.0.join("final.mp4").as_os_str())
            );
            codec(command)
        },
        &mut |input| Ok(format!("\n{}\n", input.current_html)),
        || false,
    )
    .unwrap();
    assert!(!result.applied);
    assert_eq!(result.version, None);
    assert_eq!(result.duration, 3.0);
    assert_eq!(calls, 1);
    assert_eq!(
        film.read("scenes/scene-01/index.html"),
        "current composition"
    );
    assert_eq!(
        film.read("scenes/scene-01/.versions/versions.json"),
        r#"[{"version":1}]"#
    );
    assert_eq!(film.read("final.mp4"), "published film");
}

#[test]
fn a_linked_motion_job_cannot_redirect_its_owner_to_another_film() {
    let film = Film::fixture();
    let link = film.0.join("redirected-film");
    std::os::unix::fs::symlink(&film.0, &link).unwrap();
    let request = SceneRevisionRequest {
        workdir: &link,
        ..film.request(SceneChange::Render)
    };
    let error = admit_scene_revision(&link, 1, "scene-01", SceneChange::Render)
        .err()
        .unwrap();
    assert_eq!(error.kind(), io::ErrorKind::NotFound);
    let error = revise_scene(
        &request,
        &mut |_| panic!("a linked job must not reach the codecs"),
        &mut no_author,
        || false,
    )
    .err()
    .unwrap();
    assert_eq!(error.kind(), io::ErrorKind::NotFound);
    assert_eq!(film.read("final.mp4"), "published film");
}

#[test]
fn asset_swap_keeps_the_previous_asset_available_to_the_scene_snapshot() {
    let job = Film::fixture();
    fs::create_dir(job.0.join("scenes/scene-01/assets")).unwrap();
    let prior = r#"<img src="assets/previous.png">"#;
    fs::write(job.0.join("scenes/scene-01/index.html"), prior).unwrap();
    fs::write(
        job.0.join("scenes/scene-01/assets/previous.png"),
        b"previous",
    )
    .unwrap();
    let target = scene_asset_target(&job.0, 1, "scene-01", None).unwrap();
    assert!(!target.video);
    assert_eq!(target.reference, "assets/previous.png");
    let asset = SceneAsset {
        reference: target.reference,
        query: "A harbor at sunset".into(),
        bytes: b"new image".to_vec(),
        suffix: ".png".into(),
        attribution: json!({"provider":"fixture"}),
    };
    let result = revise_scene(
        &job.request(SceneChange::SwapAsset(&asset)),
        &mut codec,
        &mut no_author,
        || false,
    )
    .unwrap();
    assert_eq!(result.version, Some(2));
    assert_eq!(
        job.read("scenes/scene-01/index.html"),
        r#"<img src="assets/media-attempt.png">"#
    );
    assert_eq!(job.read("scenes/scene-01/.versions/2.html"), prior);
    assert_eq!(job.read("scenes/scene-01/assets/previous.png"), "previous");
    assert_eq!(
        job.read("scenes/scene-01/assets/media-attempt.png"),
        "new image"
    );
    assert_eq!(job.read("final.mp4"), "new film.mp4");
}
