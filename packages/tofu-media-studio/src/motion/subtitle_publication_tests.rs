use super::*;

const OWNER: u64 = 41;
static NEXT_JOB: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

struct Job(PathBuf);

impl Job {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "tofu-motion-publication-{}",
            format_args!(
                "{}-{}",
                std::process::id(),
                NEXT_JOB.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            )
        ));
        fs::create_dir(&path).unwrap();
        for (name, body) in [
            ("job.json", r#"{"state":"done","user_id":41}"#),
            (MEDIA, "previous film"),
            (STYLE, "previous style"),
            ("final_silent.mp4", "silent master"),
            ("final.srt", "original captions"),
        ] {
            fs::write(path.join(name), body).unwrap();
        }
        Self(path)
    }

    fn candidate(&self, name: &str) -> SubtitleRevision {
        let stage = self.0.join(name);
        fs::create_dir(&stage).unwrap();
        let media = stage.join(MEDIA);
        let style = stage.join(STYLE);
        fs::write(&media, format!("film {name}")).unwrap();
        fs::write(&style, format!("style {name}")).unwrap();
        SubtitleRevision {
            media_digest: required_digest(&media).unwrap(),
            style_digest: required_digest(&style).unwrap(),
            media,
            style,
            duration: 1.25,
            source: SourceState::capture(&self.0).unwrap(),
            owner: OWNER,
        }
    }

    fn published(&self) -> (String, String) {
        (
            fs::read_to_string(self.0.join(MEDIA)).unwrap(),
            fs::read_to_string(self.0.join(STYLE)).unwrap(),
        )
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        if self.0.exists() {
            fs::remove_dir_all(&self.0).expect("cleanup subtitle job dir");
        }
    }
}

#[test]
fn cancellation_and_invalid_candidates_preserve_the_previous_film() {
    let job = Job::new();
    let revision = job.candidate("candidate");
    assert_eq!(
        publish_subtitle_revision(&revision, || true)
            .err()
            .unwrap()
            .kind(),
        io::ErrorKind::Interrupted
    );
    assert!(!job.0.join(PENDING).exists());
    assert_eq!(
        recover_subtitle_publication(&job.0, OWNER + 1)
            .err()
            .unwrap()
            .kind(),
        io::ErrorKind::NotFound
    );
    fs::write(&revision.style, "tampered style").unwrap();
    assert_eq!(
        publish_subtitle_revision(&revision, || false)
            .err()
            .unwrap()
            .kind(),
        io::ErrorKind::InvalidData
    );
    fs::write(job.0.join("final.srt"), "new captions").unwrap();
    assert_eq!(
        publish_subtitle_revision(&revision, || false)
            .err()
            .unwrap()
            .kind(),
        io::ErrorKind::AlreadyExists
    );
    assert_eq!(
        job.published(),
        ("previous film".into(), "previous style".into())
    );
}

#[test]
fn recovery_finishes_the_same_commit_after_the_media_rename() {
    let job = Job::new();
    let revision = job.candidate("candidate");
    let stage = revision.media.parent().unwrap();
    let receipt = Publication {
        owner: OWNER,
        duration: revision.duration,
        before: revision.source,
        media: revision.media_digest,
        style: revision.style_digest,
    };
    sync_candidate(stage, &receipt).unwrap();
    let pending = job.0.join(PENDING);
    fs::rename(stage, &pending).unwrap();
    sync_directory(&job.0).unwrap();
    fs::rename(pending.join(MEDIA), job.0.join(MEDIA)).unwrap();
    sync_directory(&job.0).unwrap();
    assert_eq!(
        job.published(),
        ("film candidate".into(), "previous style".into())
    );
    let result = recover_subtitle_publication(&job.0, OWNER)
        .unwrap()
        .unwrap();
    assert_eq!(result.duration, 1.25);
    assert_eq!(
        job.published(),
        ("film candidate".into(), "style candidate".into())
    );
    assert!(recover_subtitle_publication(&job.0, OWNER)
        .unwrap()
        .is_none());
    assert!(!pending.exists());
}

#[test]
fn concurrent_candidates_cannot_overwrite_the_winner() {
    let job = Job::new();
    let candidates = ["first", "second"].map(|name| (name, job.candidate(name)));
    let outcomes = candidates.map(|(name, revision)| {
        std::thread::spawn(move || (name, publish_subtitle_revision(&revision, || false)))
    });
    let mut winner = None;
    for thread in outcomes {
        let (name, result) = thread.join().unwrap();
        match result {
            Ok(revision) => {
                assert_eq!(revision.media, job.0.canonicalize().unwrap().join(MEDIA));
                assert_eq!(revision.style, job.0.canonicalize().unwrap().join(STYLE));
                assert!(winner.replace(name).is_none());
            }
            Err(error) => assert_eq!(error.kind(), io::ErrorKind::AlreadyExists),
        }
    }
    let winner = winner.unwrap();
    assert_eq!(
        job.published(),
        (format!("film {winner}"), format!("style {winner}"))
    );
}
