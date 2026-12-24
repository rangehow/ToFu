//! Admission and detached execution of a native motion film.

use super::*;
use fs2::FileExt;
use serde_json::Map;
use std::fs;
use std::path::Path;
use tofu_front_host::routes::motion::FILM_TASK_PREFIX;
use tofu_media_studio::motion::audio::scene_text_sha256;
use tofu_media_studio::motion::film::{
    recover_film_publication, render_film, settle_film_failure, storyboard_from_subtitles,
    write_manifest, FilmRequest,
};

pub(crate) const SOURCE_BYTES: u64 = 2 * 1024 * 1024;

pub(super) fn start(
    runtime: &MotionSubtitles,
    request: StartMotionFilm,
) -> Result<Value, TaskExecutionFailure> {
    let StartMotionFilm {
        owner,
        tenant,
        payload,
        fallback_model,
        request_id,
    } = request;
    let owner_id = u64::try_from(owner)
        .ok()
        .filter(|value| *value != 0)
        .ok_or_else(|| TaskExecutionFailure::not_found("motion film"))?;
    if tenant.is_empty() {
        return Err(TaskExecutionFailure::not_found("motion film"));
    }
    let text = |key: &str| {
        payload
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
    };
    let audio_plan = if !text("audio_plan_path").is_empty() {
        let raw_plan_path = Path::new(text("audio_plan_path"));
        let content = read_source(raw_plan_path).map_err(input_error)?;
        let plan_path = raw_plan_path.canonicalize().map_err(input_error)?;
        let plan = serde_json::from_str(&content).map_err(|error| input_error(error.into()))?;
        let base = if text("audio_base_dir").is_empty() {
            plan_path
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| runtime.data_dir.clone())
        } else {
            PathBuf::from(text("audio_base_dir"))
        };
        Some((plan, base))
    } else if let Some(plan) = payload
        .get("audio_plan")
        .filter(|value| value.as_object().is_some_and(|object| !object.is_empty()))
    {
        let base = if text("audio_base_dir").is_empty() {
            runtime.data_dir.clone()
        } else {
            PathBuf::from(text("audio_base_dir"))
        };
        Some((plan.clone(), base))
    } else {
        None
    };

    let topic = text("topic").to_owned();
    let input = if !text("scenes_path").is_empty() {
        Some(read_storyboard(Path::new(text("scenes_path"))).map_err(input_error)?)
    } else if !text("srt").is_empty() {
        Some(storyboard_from_subtitles(text("srt")).map_err(input_error)?)
    } else if !text("srt_path").is_empty() {
        let content = read_source(Path::new(text("srt_path"))).map_err(input_error)?;
        Some(storyboard_from_subtitles(&content).map_err(input_error)?)
    } else {
        None
    };
    let model = if text("model").is_empty() {
        fallback_model
    } else {
        text("model").to_owned()
    };
    let jobs = runtime.data_dir.join("motion_video/jobs");
    fs::create_dir_all(&jobs).map_err(|_| unavailable())?;
    let jobs = jobs.canonicalize().map_err(|_| unavailable())?;
    // Mutable file/asset submissions have no complete byte identity here.
    let digest = (audio_plan.is_none()
        && ["srt_path", "scenes_path", "burn_in_fontsdir"]
            .into_iter()
            .all(|key| text(key).is_empty()))
    .then(|| request_digest(owner, &tenant, &model, &payload));
    let _admission = digest
        .as_ref()
        .map(|_| lock_admission(&jobs))
        .transpose()
        .map_err(|_| unavailable())?;
    if let Some(active) = digest
        .as_ref()
        .and_then(|digest| active_film(runtime, &jobs, owner, &tenant, digest))
    {
        return Ok(json!({"task_id":active,"deduped":true}));
    }
    let renderer =
        absolute_binary(motion_renderer_path(&runtime.data_dir)).ok_or_else(unavailable)?;
    let (ffmpeg, ffprobe) = motion_codec_paths(&runtime.data_dir);
    let ffmpeg = absolute_binary(ffmpeg).ok_or_else(unavailable)?;
    let ffprobe = absolute_binary(ffprobe).ok_or_else(unavailable)?;
    let id = format!("{FILM_TASK_PREFIX}{}", uuid::Uuid::new_v4().simple());
    let author_scenes = payload
        .get("scene_author")
        .and_then(Value::as_bool)
        .unwrap_or(!topic.is_empty());
    let provider = if input.is_none() || author_scenes {
        Some(
            runtime
                .model_factory
                .owner_text_provider(owner_id, &tenant, &model, &id, MAX_TOKENS_PER_ROUND as u64)
                .map_err(|_| {
                    TaskExecutionFailure::new(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "motion_scene_model_unavailable",
                        "Motion author unavailable",
                        "Configure a text model for the film owner.",
                    )
                })?,
        )
    } else {
        None
    };

    let job = jobs.join(&id);
    fs::create_dir(&job).map_err(|_| unavailable())?;
    let (width, height) = text("aspect")
        .split_once('x')
        .and_then(|(width, height)| Some((width.parse::<i64>().ok()?, height.parse::<i64>().ok()?)))
        .unwrap_or((1080, 1440));
    let quality = if text("quality").is_empty() {
        "standard"
    } else {
        text("quality")
    };
    let max_scenes = payload
        .get("max_scenes")
        .and_then(|value| value.as_u64().or_else(|| value.as_str()?.parse().ok()))
        .unwrap_or(8)
        .clamp(1, 24);
    let lang = if text("lang").is_empty() {
        "zh".to_owned()
    } else {
        text("lang").to_owned()
    };
    let creative_mode = if text("creative_mode").is_empty() {
        "standard"
    } else {
        text("creative_mode")
    };
    let alignment = if text("alignment").is_empty() {
        "strict"
    } else {
        text("alignment")
    };
    let parallel = payload
        .get("parallel")
        .and_then(|v| v.as_u64().or_else(|| v.as_str()?.parse().ok()))
        .unwrap_or(1)
        .clamp(1, 8);
    let author_token_budget = payload
        .get("author_token_budget")
        .and_then(|v| v.as_u64().or_else(|| v.as_str()?.parse().ok()));
    let manifest = json!({
        "task_id":id,"user_id":owner,"tenant_id":tenant,"film_publication_version":1,
        "initial_request_digest":digest,
        "topic":topic,"width":width,"height":height,"quality":quality,
        "creative_mode":creative_mode,"alignment":alignment,"parallel":parallel,
        "author_token_budget":author_token_budget,"scene_author":author_scenes,
        "state":"running","model":model,"narration":payload.get("narration").and_then(Value::as_bool).unwrap_or(true),
        "burn_in":payload.get("burn_in").and_then(Value::as_bool).unwrap_or(false),
        "burn_in_fontsdir":text("burn_in_fontsdir"),"lang":lang,"source_kind":"motion-video",
        "voice":text("voice"),"speed":payload.get("speed"),
        "created_at":now_millis() as f64 / 1000.0,
    });
    if write_manifest(&job, &manifest).is_err() {
        let _ = fs::remove_dir_all(&job);
        return Err(unavailable());
    }
    let task = Arc::new(Task {
        id: id.clone(),
        owner,
        tenant,
        request_id,
        created_at: now_millis(),
        cancel: CancelToken::new(),
        phase: Mutex::new(Phase::Rendering),
        initial_phase: "render",
    });
    let worker_job = job.clone();
    let push = Arc::clone(&runtime.push);
    let speech_routes = runtime.speech_routes.clone();
    let async_runtime = tokio::runtime::Handle::try_current().ok();
    let started = runtime.spawn(task, move |task| {
        let result = (|| {
            let scenes = match input {
                Some(scenes) => scenes,
                None => plan_film(provider.as_deref(), &model, &topic, &lang, max_scenes, &task.cancel)?,
            };
            render_film(
                &FilmRequest { directory: &worker_job, manifest: &manifest, scenes: &scenes,
                    renderer: &renderer, ffmpeg: &ffmpeg, ffprobe: &ffprobe,
                    audio_plan: audio_plan.as_ref().map(|(plan, base)| (plan, base.as_path())) },
                &mut |command| {
                    let timeout = if command.get_program() == ffprobe.as_os_str() { FRAME_DEADLINE } else { BURN_DEADLINE };
                    execute_native_program(command, timeout, &task.cancel)
                },
                &mut |scene, baseline| {
                    if !author_scenes {
                        return Ok(None);
                    }
                    let packet = tofu_media_studio::motion::creative_plan::frame_packet(scene, None);
                    let instruction = format!(
                        "Author a legible motion composition for this storyboard scene following its creative brief:\n{packet}"
                    );
                    let input = SceneAuthorInput {
                        scene,
                        current_html: baseline,
                        instruction: &instruction,
                    };
                    match author_scene(provider.as_deref(), &model, input, &task.cancel) {
                        Ok(html) => Ok(Some(html)),
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => Err(error),
                        Err(_) => Ok(None),
                    }
                },
                &mut |text| speak_owned(
                    speech_routes.as_deref(), async_runtime.as_ref(), task, text,
                    manifest["voice"].as_str().unwrap_or_default(),
                    manifest["speed"].as_f64().or_else(|| manifest["speed"].as_str()?.parse().ok()),
                ),
                |scene_id| {
                    push.deliver(CHANNEL, &task.id, &task.owner.to_string(), None,
                        Arc::from(json!({"channel":CHANNEL,"type":"scene_done","taskId":task.id,"scene_id":scene_id,"ok":true}).to_string()));
                },
                || task.begin_publication(),
            )
        })();
        if result.is_err() {
            match settle_film_failure(&worker_job, owner_id, &task.tenant, task.cancel.is_cancelled()) {
                Ok(Some(published)) => return Ok(published),
                Ok(None) => {}
                Err(error) => return Err(io::Error::new(io::ErrorKind::WouldBlock, error)),
            }
        }
        result
    });
    if let Err(error) = started {
        let _ = fs::remove_dir_all(&job);
        return Err(error);
    }
    Ok(json!({"task_id":id,"deduped":false}))
}

pub(super) fn recover(
    runtime: &MotionSubtitles,
    owner: i64,
    tenant: &str,
    task: &str,
) -> Result<(), TaskExecutionFailure> {
    if !task.starts_with(FILM_TASK_PREFIX) || !valid_motion_job_id(task) {
        return Ok(());
    }
    let job = runtime.data_dir.join("motion_video/jobs").join(task);
    if u64::try_from(owner)
        .ok()
        .map(|owner| recover_film_publication(&job, owner, tenant))
        .is_some_and(|result| result.is_err_and(|error| error.kind() != io::ErrorKind::NotFound))
    {
        return Err(unavailable());
    }
    Ok(())
}

pub(super) fn check_parent(
    directory: &Path,
    owner: i64,
    tenant: &str,
    task: &str,
) -> Result<(), TaskExecutionFailure> {
    let not_found = || TaskExecutionFailure::not_found(task);
    if !fs::symlink_metadata(directory).is_ok_and(|metadata| metadata.is_dir()) {
        return Err(not_found());
    }
    let bytes = crate::slide_page_inventory::read_regular_nofollow_bounded(
        &directory.join("job.json"),
        SOURCE_BYTES,
    )
    .map_err(|_| not_found())?;
    let manifest: Value = serde_json::from_slice(&bytes).map_err(|_| not_found())?;
    if manifest.get("tenant_id").is_none() && manifest.get("film_publication_version").is_none() {
        return Ok(());
    }
    let owner = u64::try_from(owner).map_err(|_| not_found())?;
    recover_film_publication(directory, owner, tenant)
        .map(|_| ())
        .map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                not_found()
            } else {
                unavailable()
            }
        })
}

fn request_digest(owner: i64, tenant: &str, model: &str, payload: &Map<String, Value>) -> String {
    let mut request = json!([tenant, owner, model, payload]);
    request.sort_all_objects();
    scene_text_sha256(&request.to_string())
}

fn lock_admission(jobs: &Path) -> io::Result<fs::File> {
    let file = crate::instance_lock::open_lockfile_nofollow(&jobs.join(".film-admission.lock"))?;
    FileExt::lock_exclusive(&file)?;
    Ok(file)
}

fn active_film(
    runtime: &MotionSubtitles,
    jobs: &Path,
    owner: i64,
    tenant: &str,
    digest: &str,
) -> Option<String> {
    let tasks = lock(&runtime.tasks);
    tasks.values().find_map(|worker| {
        let task = &worker.task;
        if task.owner != owner
            || task.tenant != tenant
            || !task.id.starts_with(FILM_TASK_PREFIX)
            || worker.thread.is_finished()
            || matches!(*lock(&task.phase), Phase::Settled { .. })
        {
            return None;
        }
        let job_dir = jobs.join(&task.id);
        if !fs::symlink_metadata(&job_dir).is_ok_and(|metadata| metadata.is_dir()) {
            return None;
        }
        let bytes = crate::slide_page_inventory::read_regular_nofollow_bounded(
            &job_dir.join("job.json"),
            SOURCE_BYTES,
        )
        .ok()?;
        let manifest: Value = serde_json::from_slice(&bytes).ok()?;
        (manifest["initial_request_digest"].as_str() == Some(digest)
            && manifest["task_id"] == task.id
            && manifest["user_id"] == owner
            && manifest["tenant_id"] == tenant
            && manifest["state"] == "running")
            .then(|| task.id.clone())
    })
}

pub(super) fn speak_owned(
    routes: Option<&tofu_front_host::routes::NativeRoutes>,
    runtime: Option<&tokio::runtime::Handle>,
    task: &Task,
    text: &str,
    voice: &str,
    speed: Option<f64>,
) -> io::Result<Option<Vec<u8>>> {
    let (Some(routes), Some(runtime)) = (routes, runtime) else {
        return Ok(None);
    };
    block_on_provider(
        runtime,
        task,
        tofu_front_host::routes::motion::synthesize_motion_speech(
            routes,
            task.owner,
            &task.tenant,
            text,
            voice,
            speed,
        ),
    )
}

fn read_source(path: &Path) -> io::Result<String> {
    let bytes = crate::slide_page_inventory::read_regular_nofollow_bounded(path, SOURCE_BYTES)?;
    String::from_utf8(bytes).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn read_storyboard(path: &Path) -> io::Result<Vec<Value>> {
    let mut storyboard: Value = serde_json::from_str(&read_source(path)?)?;
    let scenes = if storyboard.is_array() {
        storyboard
    } else {
        storyboard["scenes"].take()
    };
    serde_json::from_value(scenes).map_err(Into::into)
}

fn plan_film(
    provider: Option<&dyn ProviderPort>,
    model: &str,
    topic: &str,
    lang: &str,
    max_scenes: u64,
    cancel: &CancelToken,
) -> io::Result<Vec<Value>> {
    let provider = provider.ok_or_else(|| io::Error::other("motion author is unavailable"))?;
    let prompt = ProviderRequest::new(model.to_owned(), vec![
        Message::text(Role::System, "Draft a timed video storyboard as a JSON array. Each scene has text, on_screen, visual, craft_role, and duration_s. Use the requested language. Do not invent evidence or citations."),
        Message::text(Role::User, json!({"topic":topic,"language":lang,"maximumScenes":max_scenes}).to_string()),
    ], 1, false);
    let ProviderOutcome::Completed {
        text,
        tool_calls,
        finish_reason,
        ..
    } = provider.stream(&prompt, &mut |_| {}, cancel)
    else {
        return Err(io::Error::other(
            "motion author did not finish the storyboard",
        ));
    };
    if !tool_calls.is_empty() || !matches!(finish_reason.as_str(), "stop" | "end_turn") {
        return Err(io::Error::other(
            "motion author did not return a complete storyboard",
        ));
    }
    let text = text.trim();
    let json = text
        .strip_prefix("\x60\x60\x60json\n")
        .and_then(|body| body.strip_suffix("\x60\x60\x60"))
        .unwrap_or(text);
    let mut scenes: Vec<Value> = serde_json::from_str(json)?;
    if scenes.is_empty() || scenes.len() as u64 > max_scenes {
        return Err(io::Error::other(
            "motion author returned an invalid number of scenes",
        ));
    }
    let mut time = 0.0;
    for (index, scene) in scenes.iter_mut().enumerate() {
        let duration = scene["duration_s"]
            .as_f64()
            .filter(|duration| (0.5..=60.0).contains(duration))
            .ok_or_else(|| io::Error::other("motion author returned invalid timing"))?;
        scene["id"] = json!(format!("scene-{:03}", index + 1));
        scene["start"] = json!(time);
        time += duration;
        scene["end"] = json!(time);
    }
    Ok(scenes)
}

fn input_error(error: io::Error) -> TaskExecutionFailure {
    TaskExecutionFailure::new(
        StatusCode::BAD_REQUEST,
        "invalid_motion_input",
        "Invalid motion source",
        error.to_string(),
    )
}

#[cfg(test)]
#[path = "motion_film_owner_tests.rs"]
mod tests;

#[cfg(all(test, unix))]
mod nofollow_tests {
    use super::*;
    use crate::execution_host::NativeEngineConfig;
    use std::os::unix::fs::symlink;

    #[test]
    fn motion_film_read_source_and_manifests_reject_symlinks_and_oversized_files() {
        let root = tempfile::tempdir().expect("tempdir");
        let real_srt = root.path().join("real.srt");
        fs::write(&real_srt, "1\n00:00:00,000 --> 00:00:01,000\nHi\n").unwrap();
        let link_srt = root.path().join("link.srt");
        symlink(&real_srt, &link_srt).unwrap();
        let err = read_source(&link_srt).expect_err("symlinked source refused");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        let legacy_dir = root.path().join("legacy-huge");
        fs::create_dir_all(&legacy_dir).unwrap();
        let mut padded = br#"{"task_id":"legacy","state":"done"}"#.to_vec();
        padded.resize((SOURCE_BYTES as usize) + 1, b' ');
        fs::write(legacy_dir.join("job.json"), &padded).unwrap();
        let err = check_parent(&legacy_dir, 7, "1", "legacy")
            .expect_err("oversized parent manifest refused");
        assert_eq!(err.status, StatusCode::NOT_FOUND);

        let jobs = root.path().join("motion_video/jobs");
        let id = format!("{FILM_TASK_PREFIX}symlink01");
        fs::create_dir_all(jobs.join(&id)).unwrap();
        let digest = "abc123";
        let real_manifest = root.path().join("outside-job.json");
        fs::write(
            &real_manifest,
            json!({
                "task_id": id,
                "initial_request_digest": digest,
                "state": "running",
                "user_id": 7,
                "tenant_id": "1",
            })
            .to_string(),
        )
        .unwrap();
        symlink(&real_manifest, jobs.join(&id).join("job.json")).unwrap();
        let runtime = MotionSubtitles::new(
            root.path().to_path_buf(),
            Arc::new(PushHub::new()),
            Arc::new(NativeEnginePortsFactory::new(NativeEngineConfig::default())),
            None,
        );
        let task = Arc::new(Task {
            id: id.clone(),
            owner: 7,
            tenant: "1".into(),
            request_id: "req".into(),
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
        assert!(active_film(&runtime, &jobs, 7, "1", digest).is_none());
        drop(finish);
    }

    #[test]
    fn motion_film_owner_lock_admission_rejects_symlinks_and_fifo_and_uses_0600() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::mpsc;

        for existing in [true, false] {
            let root = tempfile::tempdir().expect("tempdir");
            let jobs = root.path().join("jobs");
            fs::create_dir_all(&jobs).expect("mkdir jobs");
            let victim = root.path().join("victim");
            if existing {
                fs::write(&victim, b"keep").expect("write victim");
            }
            symlink(&victim, jobs.join(".film-admission.lock")).expect("symlink");
            let err = lock_admission(&jobs).expect_err("symlink admission lock must be rejected");
            assert_ne!(err.kind(), io::ErrorKind::NotFound);
            if existing {
                assert_eq!(fs::read(&victim).expect("read victim"), b"keep");
            } else {
                assert!(
                    !victim.exists(),
                    "dangling symlink target must not be created"
                );
            }
        }

        let root = tempfile::tempdir().expect("tempdir");
        let jobs = root.path().join("jobs");
        fs::create_dir_all(&jobs).expect("mkdir jobs");
        let fifo = jobs.join(".film-admission.lock");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("run mkfifo");
        assert!(status.success(), "mkfifo failed: {status}");

        let jobs_thread = jobs.clone();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(lock_admission(&jobs_thread).map(|_| ()));
        });
        let res = match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(res) => res,
            Err(_) => {
                #[cfg(target_os = "linux")]
                let _unblock = rustix::fs::open(
                    &fifo,
                    rustix::fs::OFlags::RDWR | rustix::fs::OFlags::NONBLOCK,
                    rustix::fs::Mode::empty(),
                );
                panic!("lock_admission blocked on FIFO lock");
            }
        };
        assert_eq!(
            res.expect_err("FIFO admission lock must be rejected")
                .kind(),
            io::ErrorKind::PermissionDenied
        );

        let ok_root = tempfile::tempdir().expect("tempdir");
        let _guard = lock_admission(ok_root.path()).expect("regular admission lock");
        let mode = fs::symlink_metadata(ok_root.path().join(".film-admission.lock"))
            .expect("lock metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "admission lock must be 0o600");
    }
}
