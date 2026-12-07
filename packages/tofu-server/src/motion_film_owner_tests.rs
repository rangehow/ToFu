use super::*;
use crate::execution_host::NativeEngineConfig;

#[test]
fn exact_inline_resubmissions_reuse_only_a_live_attempt_in_the_same_scope() {
    let root =
        std::env::temp_dir().join(format!("tofu-motion-film-owner-{}", uuid::Uuid::new_v4()));
    let runtime = MotionSubtitles::new(
        root.clone(),
        Arc::new(PushHub::new()),
        Arc::new(NativeEnginePortsFactory::new(NativeEngineConfig::default())),
        None,
    );
    let jobs = root.join("motion_video/jobs");
    let id = format!("{FILM_TASK_PREFIX}{}", uuid::Uuid::new_v4().simple());
    fs::create_dir_all(jobs.join(&id)).unwrap();
    let payload = json!({"srt":"1\n00:00:00,000 --> 00:00:03,000\nFixture\n", "scene_author":false, "narration":false})
        .as_object().unwrap().clone();
    let digest = request_digest(23, "17", "fixture-model", &payload);
    let mut manifest = json!({"task_id":id,"initial_request_digest":digest,"state":"running","user_id":23,"tenant_id":"17"});
    write_manifest(&jobs.join(&id), &manifest).unwrap();
    let task = Arc::new(Task {
        id: id.clone(),
        owner: 23,
        tenant: "17".into(),
        request_id: "fixture-request".into(),
        created_at: now_millis(),
        cancel: CancelToken::new(),
        phase: Mutex::new(Phase::Rendering),
        initial_phase: "render",
    });
    let (finish, waiting) = std::sync::mpsc::channel::<()>();
    runtime
        .spawn(task, move |_| {
            let _ = waiting.recv();
            Ok(json!({}))
        })
        .unwrap();
    let start_again = || {
        start(
            &runtime,
            StartMotionFilm {
                owner: 23,
                tenant: "17".into(),
                payload: payload.clone(),
                fallback_model: "fixture-model".into(),
                request_id: "repeat".into(),
            },
        )
        .unwrap()
    };
    std::thread::scope(|scope| {
        let first = scope.spawn(start_again);
        assert_eq!(start_again(), json!({"task_id":id,"deduped":true}));
        assert_eq!(first.join().unwrap(), json!({"task_id":id,"deduped":true}));
    });
    assert!(active_film(&runtime, &jobs, 24, "17", &digest).is_none());
    assert!(active_film(&runtime, &jobs, 23, "18", &digest).is_none());
    let other_model = request_digest(23, "17", "changed-model", &payload);
    assert!(active_film(&runtime, &jobs, 23, "17", &other_model).is_none());
    manifest["state"] = json!("error");
    write_manifest(&jobs.join(&id), &manifest).unwrap();
    assert!(active_film(&runtime, &jobs, 23, "17", &digest).is_none());
    drop(finish);
    drop(runtime);
    fs::remove_dir_all(root).unwrap();
}
