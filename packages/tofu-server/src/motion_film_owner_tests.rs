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

#[test]
fn start_rejects_invalid_owner_tenant_sources_and_missing_runtime_binaries() {
    let root = tempfile::tempdir().expect("tempdir");
    let runtime = MotionSubtitles::new(
        root.path().to_path_buf(),
        Arc::new(PushHub::new()),
        Arc::new(NativeEnginePortsFactory::new(NativeEngineConfig::default())),
        None,
    );

    // Zero/negative owner or empty tenant -> 404 not_found.
    for (owner, tenant) in [(0, "1"), (-1, "1"), (7, "")] {
        let err = start(
            &runtime,
            StartMotionFilm {
                owner,
                tenant: tenant.into(),
                payload: Map::new(),
                fallback_model: "model".into(),
                request_id: "req-1".into(),
            },
        )
        .expect_err("invalid identity refused");
        assert_eq!(err.status, StatusCode::NOT_FOUND);
        assert_eq!(err.code, "task_not_found");
    }

    // Bad audio_plan_path, invalid JSON audio_plan_path, bad scenes_path, bad srt -> 400 invalid_motion_input.
    let bad_json = root.path().join("bad-plan.json");
    fs::write(&bad_json, "{not-json").unwrap();
    let bad_payloads = [
        json!({"audio_plan_path": root.path().join("missing.json")}),
        json!({"audio_plan_path": bad_json}),
        json!({"scenes_path": root.path().join("missing-scenes.json")}),
        json!({"srt_path": root.path().join("missing.srt")}),
        json!({"srt": "not a valid srt file"}),
    ];
    for payload in bad_payloads {
        let err = start(
            &runtime,
            StartMotionFilm {
                owner: 7,
                tenant: "1".into(),
                payload: payload.as_object().unwrap().clone(),
                fallback_model: "model".into(),
                request_id: "req-bad-input".into(),
            },
        )
        .expect_err("invalid source must fail with 400");
        assert_eq!(err.status, StatusCode::BAD_REQUEST);
        assert_eq!(err.code, "invalid_motion_input");
    }

    // read_source rejects directories and oversized (>2 MiB) files.
    let dir_err = read_source(root.path()).expect_err("directory rejected");
    assert_eq!(dir_err.kind(), io::ErrorKind::InvalidData);
    let oversized = root.path().join("huge.srt");
    fs::write(&oversized, vec![b'a'; (SOURCE_BYTES as usize) + 1]).unwrap();
    let size_err = read_source(&oversized).expect_err("oversized file rejected");
    assert_eq!(size_err.kind(), io::ErrorKind::InvalidData);

    // read_storyboard parses both array form and {scenes: [...]} object form.
    let arr_path = root.path().join("scenes-arr.json");
    fs::write(&arr_path, r#"[{"text":"one"}]"#).unwrap();
    assert_eq!(read_storyboard(&arr_path).unwrap().len(), 1);
    let obj_path = root.path().join("scenes-obj.json");
    fs::write(&obj_path, r#"{"scenes":[{"text":"one"},{"text":"two"}]}"#).unwrap();
    assert_eq!(read_storyboard(&obj_path).unwrap().len(), 2);

    // Missing renderer/codec binaries in isolated data_dir -> 503 unavailable.
    let valid_srt = "1\n00:00:00,000 --> 00:00:03,000\nHello motion\n";
    let err = start(
        &runtime,
        StartMotionFilm {
            owner: 7,
            tenant: "1".into(),
            payload: json!({"srt": valid_srt, "scene_author": false})
                .as_object()
                .unwrap()
                .clone(),
            fallback_model: "model".into(),
            request_id: "req-missing-bins".into(),
        },
    )
    .expect_err("missing renderer must fail with 503");
    assert_eq!(err.status, StatusCode::SERVICE_UNAVAILABLE);
}

#[test]
fn plan_film_validates_provider_outcomes_fenced_json_scene_bounds_and_timings() {
    struct StaticProvider(ProviderOutcome);
    impl ProviderPort for StaticProvider {
        fn stream(
            &self,
            _request: &ProviderRequest,
            _on_item: &mut dyn FnMut(tofu_core_rs::engine::ports::StreamItem),
            _cancel: &CancelToken,
        ) -> ProviderOutcome {
            self.0.clone()
        }
    }

    let cancel = CancelToken::new();
    let err = plan_film(None, "m", "topic", "en", 4, &cancel).expect_err("missing provider");
    assert!(err.to_string().contains("unavailable"));

    let cancelled = StaticProvider(ProviderOutcome::Cancelled {
        partial_text: String::new(),
    });
    let err = plan_film(Some(&cancelled), "m", "topic", "en", 4, &cancel)
        .expect_err("cancelled outcome rejected");
    assert!(err.to_string().contains("did not finish"));

    let truncated = StaticProvider(ProviderOutcome::Completed {
        text: "[]".into(),
        tool_calls: Vec::new(),
        finish_reason: "length".into(),
        usage: json!({}),
        reasoning_blocks: Vec::new(),
    });
    let err = plan_film(Some(&truncated), "m", "topic", "en", 4, &cancel)
        .expect_err("non-stop finish reason rejected");
    assert!(err.to_string().contains("complete storyboard"));

    let empty = StaticProvider(ProviderOutcome::Completed {
        text: "[]".into(),
        tool_calls: Vec::new(),
        finish_reason: "stop".into(),
        usage: json!({}),
        reasoning_blocks: Vec::new(),
    });
    let err =
        plan_film(Some(&empty), "m", "topic", "en", 4, &cancel).expect_err("empty scenes rejected");
    assert!(err.to_string().contains("invalid number of scenes"));

    let bad_duration = StaticProvider(ProviderOutcome::Completed {
        text: r#"[{"text":"too short","duration_s":0.1}]"#.into(),
        tool_calls: Vec::new(),
        finish_reason: "stop".into(),
        usage: json!({}),
        reasoning_blocks: Vec::new(),
    });
    let err = plan_film(Some(&bad_duration), "m", "topic", "en", 4, &cancel)
        .expect_err("out-of-range duration rejected");
    assert!(err.to_string().contains("invalid timing"));

    let fenced = StaticProvider(ProviderOutcome::Completed {
        text: "```json\n[{\"text\":\"Intro\",\"duration_s\":2.5},{\"text\":\"Detail\",\"duration_s\":4.0}]\n```".into(),
        tool_calls: Vec::new(),
        finish_reason: "end_turn".into(),
        usage: json!({}),
        reasoning_blocks: Vec::new(),
    });
    let scenes =
        plan_film(Some(&fenced), "m", "topic", "en", 4, &cancel).expect("valid storyboard");
    assert_eq!(scenes.len(), 2);
    assert_eq!(scenes[0]["id"], "scene-001");
    assert_eq!(scenes[0]["start"], 0.0);
    assert_eq!(scenes[0]["end"], 2.5);
    assert_eq!(scenes[1]["id"], "scene-002");
    assert_eq!(scenes[1]["start"], 2.5);
    assert_eq!(scenes[1]["end"], 6.5);
}

#[test]
fn check_parent_and_recover_enforce_ownership_legacy_compatibility_and_task_id_bounds() {
    let root = tempfile::tempdir().expect("tempdir");
    let runtime = MotionSubtitles::new(
        root.path().to_path_buf(),
        Arc::new(PushHub::new()),
        Arc::new(NativeEnginePortsFactory::new(NativeEngineConfig::default())),
        None,
    );

    // recover ignores non-film ids, invalid ids, and absent film dirs.
    recover(&runtime, 7, "1", "subtitle-123").expect("non-film ignored");
    recover(&runtime, 7, "1", "film-../escape").expect("invalid id ignored");
    recover(&runtime, 7, "1", &format!("{FILM_TASK_PREFIX}abc123")).expect("absent dir ok");

    // check_parent rejects missing directory or missing/corrupt job.json.
    let missing_dir = root.path().join("missing-job");
    assert_eq!(
        check_parent(&missing_dir, 7, "1", "t1")
            .expect_err("missing dir")
            .status,
        StatusCode::NOT_FOUND
    );
    let legacy_dir = root.path().join("legacy-job");
    fs::create_dir_all(&legacy_dir).unwrap();
    fs::write(legacy_dir.join("job.json"), "{corrupt").unwrap();
    assert_eq!(
        check_parent(&legacy_dir, 7, "1", "t1")
            .expect_err("corrupt manifest")
            .status,
        StatusCode::NOT_FOUND
    );

    // Legacy manifest without tenant_id or film_publication_version passes check_parent.
    fs::write(
        legacy_dir.join("job.json"),
        r#"{"task_id":"legacy","state":"done"}"#,
    )
    .unwrap();
    check_parent(&legacy_dir, 7, "1", "legacy").expect("legacy manifest accepted");

    // Scoped v1 manifest enforces exact owner and tenant.
    let owned_dir = root.path().join("owned-job");
    fs::create_dir_all(&owned_dir).unwrap();
    write_manifest(
        &owned_dir,
        &json!({"task_id":"owned","user_id":7,"tenant_id":"tenant-a","film_publication_version":1,"state":"done"}),
    )
    .unwrap();
    assert_eq!(
        check_parent(&owned_dir, 8, "tenant-a", "owned")
            .expect_err("wrong owner refused")
            .status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        check_parent(&owned_dir, 7, "tenant-b", "owned")
            .expect_err("wrong tenant refused")
            .status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        check_parent(&owned_dir, -1, "tenant-a", "owned")
            .expect_err("negative owner refused")
            .status,
        StatusCode::NOT_FOUND
    );
}

#[test]
fn film_task_lifecycle_delivers_push_events_and_handles_cancellation_and_failure_settlement() {
    use tofu_front_host::push::client::{Outgoing, PushClient};

    let push = Arc::new(PushHub::new());
    let client = Arc::new(PushClient::new("7".into(), "film-sub".into(), 64));
    let sid = push
        .register(Arc::clone(&client), push.generation())
        .unwrap();

    let drain = || {
        let mut frames = Vec::new();
        while let Some(Outgoing::Text(text)) = client.try_next() {
            frames.push(serde_json::from_str::<Value>(&text).unwrap());
        }
        frames
    };

    // 1. Happy path: scene_done push -> begin_publication blocks late stop -> settle(Ok) emits final + done.
    let ok_id = format!("{FILM_TASK_PREFIX}ok001");
    push.subscribe(sid, CHANNEL, &ok_id);
    let ok_task = Arc::new(Task {
        id: ok_id.clone(),
        owner: 7,
        tenant: "1".into(),
        request_id: "req-ok".into(),
        created_at: 1000,
        cancel: CancelToken::new(),
        phase: Mutex::new(Phase::Rendering),
        initial_phase: "render",
    });
    assert!(speak_owned(None, None, &ok_task, "hello", "alloy", None)
        .expect("no speech routes returns None")
        .is_none());
    push.deliver(
        CHANNEL,
        &ok_task.id,
        &ok_task.owner.to_string(),
        None,
        Arc::from(
            json!({"channel":CHANNEL,"type":"scene_done","taskId":ok_task.id,"scene_id":"scene-001","ok":true})
                .to_string(),
        ),
    );
    assert!(ok_task.begin_publication());
    assert!(
        !ok_task.stop(),
        "stop must be refused once publication began"
    );
    ok_task.settle(Ok(json!({"videoUrl": "/v/ok.mp4"})), &push);
    let replay = ok_task.replay();
    assert_eq!(replay.status, "done");
    assert_eq!(replay.events.len(), 3);
    assert_eq!(replay.events[0]["type"], "phase");
    assert_eq!(replay.events[1]["type"], "final");
    assert_eq!(replay.events[2]["type"], "done");
    let frames = drain();
    let types: Vec<&str> = frames.iter().filter_map(|f| f["type"].as_str()).collect();
    assert_eq!(types, vec!["scene_done", "final", "done"]);

    // 2. Cancellation path: stop() while Rendering cancels token, blocks publication, settles aborted.
    let cancel_id = format!("{FILM_TASK_PREFIX}cancel002");
    push.subscribe(sid, CHANNEL, &cancel_id);
    let cancel_task = Arc::new(Task {
        id: cancel_id.clone(),
        owner: 7,
        tenant: "1".into(),
        request_id: "req-cancel".into(),
        created_at: 1000,
        cancel: CancelToken::new(),
        phase: Mutex::new(Phase::Rendering),
        initial_phase: "render",
    });
    assert!(cancel_task.stop());
    assert!(cancel_task.cancel.is_cancelled());
    assert!(!cancel_task.begin_publication());
    cancel_task.settle(
        Err(io::Error::new(io::ErrorKind::Interrupted, "aborted")),
        &push,
    );
    assert_eq!(cancel_task.replay().status, "aborted");
    let frames = drain();
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0]["type"], "aborted");

    // 3. Failure path: settles with motion_film_render_failed error frame on PushHub.
    let fail_id = format!("{FILM_TASK_PREFIX}fail003");
    push.subscribe(sid, CHANNEL, &fail_id);
    let fail_task = Arc::new(Task {
        id: fail_id.clone(),
        owner: 7,
        tenant: "1".into(),
        request_id: "req-fail".into(),
        created_at: 1000,
        cancel: CancelToken::new(),
        phase: Mutex::new(Phase::Rendering),
        initial_phase: "render",
    });
    fail_task.settle(Err(io::Error::other("codec boom")), &push);
    let fail_replay = fail_task.replay();
    assert_eq!(fail_replay.status, "error");
    assert_eq!(
        fail_replay.error.as_ref().unwrap()["kind"],
        "motion_film_render_failed"
    );
    let frames = drain();
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0]["type"], "error");
    assert_eq!(frames[0]["error"]["kind"], "motion_film_render_failed");

    // 4. DurablePending (WouldBlock on film task) leaves task running and emits no terminal frame.
    let pending_id = format!("{FILM_TASK_PREFIX}pending004");
    push.subscribe(sid, CHANNEL, &pending_id);
    let pending_task = Arc::new(Task {
        id: pending_id,
        owner: 7,
        tenant: "1".into(),
        request_id: "req-pending".into(),
        created_at: 1000,
        cancel: CancelToken::new(),
        phase: Mutex::new(Phase::Rendering),
        initial_phase: "render",
    });
    pending_task.settle(
        Err(io::Error::new(io::ErrorKind::WouldBlock, "lock busy")),
        &push,
    );
    assert_eq!(pending_task.replay().status, "running");
    assert!(drain().is_empty());
}
