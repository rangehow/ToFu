use super::*;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

struct Film(PathBuf);

impl Film {
    fn new() -> Self {
        static NEXT_FILM: AtomicUsize = AtomicUsize::new(0);
        let temp = std::env::temp_dir().canonicalize().unwrap();
        let folder = temp.join(format!(
            "tofu-motion-film-{}-{}",
            std::process::id(),
            NEXT_FILM.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&folder).unwrap();
        write_manifest(
            &folder,
            &json!({
                "task_id": folder.file_name().unwrap().to_str().unwrap(),
                "user_id":23, "tenant_id":"17", "film_publication_version":1, "state":"running",
            }),
        )
        .unwrap();
        Self(folder)
    }

    fn manifest(&self) -> Value {
        serde_json::from_slice(&fs::read(self.0.join("job.json")).unwrap()).unwrap()
    }
}

impl Drop for Film {
    fn drop(&mut self) {
        if self.0.exists() {
            fs::remove_dir_all(&self.0).expect("cleanup film test dir");
        }
    }
}

#[test]
fn recover_a_committed_film_without_overwriting_it_as_failed() {
    let film = Film::new();
    let candidate = film.0.join("candidate.mp4");
    write_file(&candidate, b"verified film fixture").unwrap();
    let mut final_manifest = film.manifest();
    final_manifest["state"] = json!("done");
    final_manifest["duration"] = json!(6.0);
    let blocker = film.0.join("final.mp4");
    let result = publish_film(&film.0, &candidate, &final_manifest, || {
        fs::create_dir(&blocker).unwrap();
        true
    });
    let err = result.unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    assert!(
        err.to_string().contains("not a regular file"),
        "unexpected publish blocker error: {err:?}"
    );
    assert!(scene_publication::is_pending(&film.0).unwrap());
    assert_eq!(film.manifest()["state"], "running");
    assert_eq!(
        recover_film_publication(&film.0, 23, "18")
            .unwrap_err()
            .kind(),
        io::ErrorKind::NotFound
    );
    assert_eq!(
        recover_film_publication(&film.0, 11, "17")
            .unwrap_err()
            .kind(),
        io::ErrorKind::NotFound
    );
    let settle_err = settle_film_failure(&film.0, 23, "17", false).unwrap_err();
    assert_eq!(settle_err.kind(), err.kind());
    assert_eq!(film.manifest()["state"], "running");

    fs::remove_dir(&blocker).unwrap();
    let recovered = recover_film_publication(&film.0, 23, "17").unwrap();
    assert_eq!(recovered, final_manifest);
    assert_eq!(
        fs::read(film.0.join("final.mp4")).unwrap(),
        b"verified film fixture"
    );
    let recovered_result = settle_film_failure(&film.0, 23, "17", false)
        .unwrap()
        .unwrap();
    assert_eq!(recovered_result["final_path"], "final.mp4");
    assert_eq!(recovered_result["duration"], 6.0);
    assert!(!scene_publication::is_pending(&film.0).unwrap());
    assert_eq!(film.manifest(), recovered);
}

#[test]
fn keeps_old_records_and_refuses_to_invent_a_terminal_for_abandoned_work() {
    let film = Film::new();
    assert_eq!(
        recover_film_publication(&film.0, 23, "17").unwrap()["state"],
        "running"
    );
    assert!(settle_film_failure(&film.0, 23, "17", true)
        .unwrap()
        .is_none());
    assert!(settle_film_failure(&film.0, 23, "17", false)
        .unwrap()
        .is_none());
    assert_eq!(film.manifest()["state"], "aborted");

    let legacy = Film::new();
    let mut manifest = legacy.manifest();
    manifest.as_object_mut().unwrap().remove("tenant_id");
    manifest
        .as_object_mut()
        .unwrap()
        .remove("film_publication_version");
    write_manifest(&legacy.0, &manifest).unwrap();
    assert_eq!(
        recover_film_publication(&legacy.0, 23, "17")
            .unwrap_err()
            .kind(),
        io::ErrorKind::NotFound
    );
    assert_eq!(legacy.manifest(), manifest);
}
