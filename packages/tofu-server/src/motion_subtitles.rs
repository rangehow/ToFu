//! Live subtitle attempts. The media crate owns durable film publication.

use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::execution_host::NativeEnginePortsFactory;
use http::StatusCode;
use serde_json::{json, Value};
use tofu_core_rs::engine::{
    cancel::CancelToken,
    ports::{ProviderPort, ProviderRequest},
    tools::command::execute_native_program,
    types::{Message, ProviderOutcome, Role},
};
use tofu_front_host::push::hub::PushHub;
use tofu_front_host::routes::{
    execution::TaskExecutionFailure,
    motion::{
        motion_codec_paths, motion_renderer_path, valid_motion_job_id, InitialMotionSource,
        SceneOperation, StartInitialVideo, StartMotionFilm, StartSceneRevision, SubtitleTaskPort,
        SubtitleTaskReplay, FILM_TASK_PREFIX, INITIAL_TASK_PREFIX, SCENE_TASK_PREFIX,
        SUBTITLE_TASK_PREFIX,
    },
};
use tofu_media_studio::motion::initial_production::{
    accept_initial_video_from_artifact, accept_initial_video_with_subtitles, render_initial_video,
    InitialVideoArtifact, InitialVideoRender, InitialVideoSpec,
};
use tofu_media_studio::motion::narration_revision::{revise_narration, NarrationRevision};
use tofu_media_studio::motion::scene_author::MAX_TOKENS_PER_ROUND;
use tofu_media_studio::motion::scene_revision::{
    admit_scene_revision, revise_scene_controlled, scene_asset_target, SceneAsset,
    SceneAuthorInput, SceneChange, SceneRevisionRequest,
};
use tofu_media_studio::motion::subtitle_revision::{
    admit_subtitle_revision, revise_subtitles_controlled, SubtitleRevisionRequest,
};

// Retain the original motion TaskRuntime replay window and codec deadlines.
const REPLAY_RETENTION: Duration = Duration::from_secs(3600);
const FRAME_DEADLINE: Duration = Duration::from_secs(120);
const BURN_DEADLINE: Duration = Duration::from_secs(1800);
const OPERATION: &str = "set_subtitle_style";
const CHANNEL: &str = "motion";

#[path = "motion_film_owner.rs"]
mod film_owner;
pub(crate) use film_owner::SOURCE_BYTES;

pub(crate) struct MotionSubtitles {
    data_dir: PathBuf,
    push: Arc<PushHub>,
    tasks: Mutex<HashMap<String, Worker>>,
    model_factory: Arc<NativeEnginePortsFactory>,
    selected_tenant: Option<u64>,
    speech_routes: Option<Arc<tofu_front_host::routes::NativeRoutes>>,
}

struct Worker {
    task: Arc<Task>,
    thread: JoinHandle<()>,
}

struct Task {
    id: String,
    owner: i64,
    tenant: String,
    request_id: String,
    created_at: i64,
    cancel: CancelToken,
    phase: Mutex<Phase>,
    initial_phase: &'static str,
}

enum Phase {
    Rendering,
    Stopping,
    Publishing,
    DurablePending,
    Settled {
        status: &'static str,
        result: Option<Value>,
        error: Option<Value>,
        finished_at: i64,
        retain_until: Instant,
    },
}

impl Task {
    fn stop(&self) -> bool {
        let mut phase = lock(&self.phase);
        match *phase {
            Phase::Rendering => {
                *phase = Phase::Stopping;
                drop(phase);
                self.cancel.cancel("user_abort");
                true
            }
            Phase::Stopping => true,
            _ => false,
        }
    }

    fn begin_publication(&self) -> bool {
        let mut phase = lock(&self.phase);
        if !matches!(*phase, Phase::Rendering) {
            return false;
        }
        *phase = Phase::Publishing;
        true
    }

    fn event(&self, seq: usize, mut payload: Value) -> Value {
        payload["seq"] = json!(seq);
        payload["taskId"] = json!(self.id);
        payload["requestId"] = json!(self.request_id);
        payload
    }

    fn replay(&self) -> SubtitleTaskReplay {
        let mut events = vec![self.event(0, json!({"type":"phase", "phase":self.initial_phase}))];
        let phase = lock(&self.phase);
        let (status, result, error, finished_at) = match &*phase {
            Phase::Settled {
                status,
                result,
                error,
                finished_at,
                ..
            } => {
                if let Some(result) = result {
                    let mut final_event = result.clone();
                    final_event["type"] = json!("final");
                    events.push(self.event(events.len(), final_event));
                }
                events.push(self.event(
                    events.len(),
                    json!({
                        "type": status, "status": status, "workerActive": false,
                        "result": result, "error": error,
                    }),
                ));
                (*status, result.clone(), error.clone(), Some(*finished_at))
            }
            _ => ("running", None, None, None),
        };
        SubtitleTaskReplay {
            request_id: self.request_id.clone(),
            events,
            status,
            created_at: self.created_at,
            finished_at,
            result,
            error,
        }
    }

    fn settle(&self, result: io::Result<Value>, push: &PushHub) {
        {
            let mut phase = lock(&self.phase);
            if (self.id.starts_with(INITIAL_TASK_PREFIX) || self.id.starts_with(FILM_TASK_PREFIX))
                && result
                    .as_ref()
                    .is_err_and(|error| error.kind() == io::ErrorKind::WouldBlock)
            {
                *phase = Phase::DurablePending;
                return;
            }
            let (status, result, error) = match result {
                _ if matches!(*phase, Phase::Stopping) => ("aborted", None, None),
                Ok(result) => ("done", Some(result), None),
                Err(error) => {
                    let (kind, message) = match (self.initial_phase, error.kind()) {
                        ("regen", io::ErrorKind::AlreadyExists) => ("motion_scene_source_changed",
                            "The scene or its film changed while the revision was running."),
                        ("regen", io::ErrorKind::TimedOut) => ("motion_scene_codec_timeout",
                            "A required scene codec operation timed out."),
                        ("regen", _) => ("motion_scene_revision_failed",
                            "The motion scene revision could not be completed."),
                        ("render", _) => ("motion_film_render_failed", "The motion film could not be completed."),
                        (_, io::ErrorKind::AlreadyExists) => ("motion_subtitle_source_changed",
                            "The film or its subtitle inputs changed while the revision was running."),
                        (_, io::ErrorKind::TimedOut) => ("motion_subtitle_codec_timeout",
                            "A required subtitle codec operation timed out."),
                        _ => ("motion_subtitle_revision_failed",
                            "The subtitle revision could not be completed."),
                    };
                    ("error", None, Some(json!({"kind":kind,"message":message})))
                }
            };
            *phase = Phase::Settled {
                status,
                result,
                error,
                finished_at: now_millis(),
                retain_until: Instant::now() + REPLAY_RETENTION,
            };
        }
        for mut event in self.replay().events.into_iter().skip(1) {
            event["channel"] = json!(CHANNEL);
            push.deliver(
                CHANNEL,
                &self.id,
                &self.owner.to_string(),
                None,
                Arc::from(event.to_string()),
            );
        }
    }
}

impl MotionSubtitles {
    pub(crate) fn new(
        data_dir: PathBuf,
        push: Arc<PushHub>,
        model_factory: Arc<NativeEnginePortsFactory>,
        storage: Option<Arc<tofu_storage_client::StorageV2Client>>,
    ) -> Self {
        let selected_tenant = storage.as_ref().and_then(|client| client.tenant_id());
        let speech_routes = storage.map(|storage| {
            tofu_front_host::routes::NativeRoutes::with_storage_client(storage)
                .with_data_dir(data_dir.clone())
        });
        Self {
            data_dir,
            push,
            tasks: Mutex::new(HashMap::new()),
            model_factory,
            selected_tenant,
            speech_routes,
        }
    }

    fn owned(
        &self,
        owner: i64,
        tenant: &str,
        task: &str,
    ) -> Result<Arc<Task>, TaskExecutionFailure> {
        let mut tasks = lock(&self.tasks);
        evict_expired(&mut tasks);
        let scoped_tenant = if task.starts_with(INITIAL_TASK_PREFIX) {
            self.initial_tenant(tenant).map(|id| id.to_string())
        } else {
            Some(tenant.to_owned())
        };
        tasks
            .get(task)
            .filter(|worker| {
                worker.task.owner == owner
                    && scoped_tenant.as_deref() == Some(worker.task.tenant.as_str())
                    && !matches!(*lock(&worker.task.phase), Phase::DurablePending)
            })
            .map(|worker| Arc::clone(&worker.task))
            .ok_or_else(|| TaskExecutionFailure::not_found(task))
    }

    fn check_parent_scope(
        &self,
        owner: i64,
        parent: &str,
        tenant: &str,
        workdir: &std::path::Path,
    ) -> Result<(), TaskExecutionFailure> {
        if parent.starts_with(FILM_TASK_PREFIX) {
            return film_owner::check_parent(workdir, owner, tenant, parent);
        }
        if !parent.starts_with(INITIAL_TASK_PREFIX) {
            return Ok(());
        }
        let remembered = self.initial_tenant(tenant).and_then(|tenant_id| {
            if !std::fs::symlink_metadata(workdir).ok()?.is_dir() {
                return None;
            }
            let bytes = crate::slide_page_inventory::read_regular_nofollow_bounded(
                &workdir.join("job.json"),
                film_owner::SOURCE_BYTES,
            )
            .ok()?;
            let saved: Value = serde_json::from_slice(&bytes).ok()?;
            (saved["tenant_id"].as_u64() == Some(tenant_id)).then_some(())
        });
        remembered.ok_or_else(|| TaskExecutionFailure::not_found(parent))
    }

    fn spawn(
        &self,
        task: Arc<Task>,
        work: impl FnOnce(&Task) -> io::Result<Value> + Send + 'static,
    ) -> Result<(), TaskExecutionFailure> {
        let mut tasks = lock(&self.tasks);
        evict_expired(&mut tasks);
        if let Some(existing) = tasks.get(&task.id) {
            if existing.task.owner != task.owner || existing.task.tenant != task.tenant {
                return Err(TaskExecutionFailure::not_found(&task.id));
            }
            if !task.id.starts_with(INITIAL_TASK_PREFIX) || !existing.thread.is_finished() {
                return Ok(());
            }
            // The media owner confirmed an unfinished job before this call.
            // Allow its retry to replace a local worker which has exited.
        }
        let push = Arc::clone(&self.push);
        let worker_task = Arc::clone(&task);
        let thread = thread::Builder::new()
            .name(task.id.clone())
            .spawn(move || worker_task.settle(work(&worker_task), &push))
            .map_err(|_| unavailable())?;
        tasks.insert(task.id.clone(), Worker { task, thread });
        Ok(())
    }
}

impl SubtitleTaskPort for MotionSubtitles {
    fn initial_tenant(&self, tenant: &str) -> Option<u64> {
        let configured = self.selected_tenant.filter(|id| *id > 0)?;
        if tenant.is_empty() || tenant.parse::<u64>().ok() == Some(configured) {
            Some(configured)
        } else {
            None
        }
    }

    fn start_initial(&self, request: StartInitialVideo) -> Result<Value, TaskExecutionFailure> {
        let StartInitialVideo {
            owner,
            tenant,
            source,
            width,
            height,
            quality,
            burn_in,
            request_id,
        } = request;
        let owner_id = u64::try_from(owner)
            .ok()
            .filter(|value| *value > 0)
            .ok_or_else(|| TaskExecutionFailure::not_found("motion video"))?;
        let tenant_id = self.initial_tenant(&tenant).ok_or_else(unavailable)?;
        let renderer =
            absolute_binary(motion_renderer_path(&self.data_dir)).ok_or_else(unavailable)?;
        let (ffmpeg, ffprobe) = motion_codec_paths(&self.data_dir);
        let ffmpeg = absolute_binary(ffmpeg).ok_or_else(unavailable)?;
        let ffprobe = absolute_binary(ffprobe).ok_or_else(unavailable)?;
        let mut spec = InitialVideoSpec {
            srt: String::new(),
            width,
            height,
            quality,
        };
        let accepted = match source {
            InitialMotionSource::InlineSrt(srt) => {
                spec.srt = srt;
                accept_initial_video_with_subtitles(
                    &self.data_dir,
                    tenant_id,
                    owner_id,
                    &spec,
                    burn_in,
                )
            }
            InitialMotionSource::OwnedSubtitles(path) => accept_initial_video_from_artifact(
                &self.data_dir,
                tenant_id,
                owner_id,
                &spec,
                burn_in,
                InitialVideoArtifact::Subtitles(&path),
            ),
            InitialMotionSource::OwnedStoryboard(path) => accept_initial_video_from_artifact(
                &self.data_dir,
                tenant_id,
                owner_id,
                &spec,
                burn_in,
                InitialVideoArtifact::Storyboard(&path),
            ),
        }
        .map_err(|error| match error.kind() {
            io::ErrorKind::NotFound => TaskExecutionFailure::not_found("motion source"),
            io::ErrorKind::InvalidData | io::ErrorKind::InvalidInput => TaskExecutionFailure::new(
                StatusCode::BAD_REQUEST,
                "invalid_motion_request",
                "Invalid motion request",
                error.to_string(),
            ),
            _ => unavailable(),
        })?;
        let id = accepted.task_id;
        let answer = json!({"task_id":id, "deduped":accepted.deduped});
        if accepted.terminal {
            return Ok(answer);
        }
        let task = Arc::new(Task {
            id,
            owner,
            tenant: tenant_id.to_string(),
            request_id,
            created_at: now_millis(),
            cancel: CancelToken::new(),
            phase: Mutex::new(Phase::Rendering),
            initial_phase: "render",
        });
        self.spawn(task, move |worker_task| {
            let outcome = render_initial_video(
                &InitialVideoRender {
                    workdir: &accepted.workdir,
                    tenant_id,
                    owner_user_id: owner_id,
                    hyperframes: &renderer,
                    ffmpeg: &ffmpeg,
                    ffprobe: &ffprobe,
                },
                &mut |command| {
                    let timeout = if command.get_program() == ffprobe.as_os_str() {
                        FRAME_DEADLINE
                    } else {
                        BURN_DEADLINE
                    };
                    execute_native_program(command, timeout, &worker_task.cancel)
                },
                || worker_task.cancel.is_cancelled(),
                || worker_task.begin_publication(),
            );
            if outcome.is_err() && initial_is_unfinished(&accepted.workdir) {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "initial video is awaiting durable settlement",
                ));
            }
            let published = outcome?;
            Ok(json!({"task_id":worker_task.id, "final_path":"final.mp4",
                "duration":published.duration, "scenes":published.scenes}))
        })?;
        Ok(answer)
    }

    fn start(
        &self,
        owner: i64,
        tenant: &str,
        parent: &str,
        style: &Value,
        request_id: &str,
    ) -> Result<Value, TaskExecutionFailure> {
        if owner <= 0 || !valid_motion_job_id(parent) {
            return Err(TaskExecutionFailure::not_found(parent));
        }
        let workdir = self.data_dir.join("motion_video").join("jobs").join(parent);
        self.check_parent_scope(owner, parent, tenant, &workdir)?;
        admit_subtitle_revision(&workdir, owner as u64, style).map_err(|error| {
            match error.kind() {
                io::ErrorKind::NotFound => TaskExecutionFailure::not_found(parent),
                io::ErrorKind::InvalidData | io::ErrorKind::InvalidInput => {
                    TaskExecutionFailure::new(
                        StatusCode::BAD_REQUEST,
                        "invalid_subtitle_revision",
                        "Invalid subtitle revision",
                        error.to_string(),
                    )
                }
                _ => unavailable(),
            }
        })?;
        let (ffmpeg, ffprobe) = motion_codec_paths(&self.data_dir);
        let ffmpeg = absolute_binary(ffmpeg).ok_or_else(unavailable)?;
        let ffprobe = absolute_binary(ffprobe).ok_or_else(unavailable)?;
        let id = format!("{SUBTITLE_TASK_PREFIX}{}", uuid::Uuid::new_v4().simple());
        let candidate_dir = workdir.join(format!(".{id}"));
        let task = Arc::new(Task {
            id: id.clone(),
            owner,
            tenant: tenant.to_owned(),
            request_id: request_id.to_owned(),
            created_at: now_millis(),
            cancel: CancelToken::new(),
            phase: Mutex::new(Phase::Rendering),
            initial_phase: "burn_in",
        });
        let parent = parent.to_owned();
        let start = json!({"task_id":id, "edit_of":parent, "op":OPERATION});
        let style = style.clone();
        self.spawn(task, move |worker_task| {
            let request = SubtitleRevisionRequest {
                workdir: &workdir,
                candidate_dir: &candidate_dir,
                task_id: &parent,
                owner_user_id: owner as u64,
                overrides: &style,
                font_name: "",
                ffmpeg: &ffmpeg,
                ffprobe: &ffprobe,
            };
            revise_subtitles_controlled(
                &request,
                &mut |command| {
                    let timeout = if command.get_args().any(|arg| arg == "libx264") {
                        BURN_DEADLINE
                    } else {
                        FRAME_DEADLINE
                    };
                    execute_native_program(command, timeout, &worker_task.cancel)
                },
                || matches!(*lock(&worker_task.phase), Phase::Stopping),
                || worker_task.begin_publication(),
            )
            .map(|published| {
                json!({
                    "applied": true, "edit_of": parent, "op": OPERATION, "style": style,
                    "final_path": "final.mp4", "duration": published.duration,
                })
            })
        })?;
        Ok(start)
    }

    fn start_scene(&self, request: StartSceneRevision) -> Result<Value, TaskExecutionFailure> {
        let StartSceneRevision {
            owner,
            tenant,
            parent,
            scene,
            operation,
            fallback_model,
            request_id,
        } = request;
        let owner_id = u64::try_from(owner)
            .ok()
            .filter(|value| *value != 0)
            .ok_or_else(|| TaskExecutionFailure::not_found(&parent))?;
        if !valid_motion_job_id(&parent) {
            return Err(TaskExecutionFailure::not_found(&parent));
        }
        let workdir = self.data_dir.join("motion_video/jobs").join(&parent);
        self.check_parent_scope(owner, &parent, &tenant, &workdir)?;
        let saved_model =
            admit_scene_revision(&workdir, owner_id, &scene, scene_change(&operation)).map_err(
                |error| match error.kind() {
                    io::ErrorKind::NotFound => TaskExecutionFailure::not_found(&parent),
                    io::ErrorKind::InvalidData | io::ErrorKind::InvalidInput => {
                        TaskExecutionFailure::new(
                            StatusCode::BAD_REQUEST,
                            "invalid_scene_revision",
                            "Invalid scene revision",
                            error.to_string(),
                        )
                    }
                    _ => unavailable(),
                },
            )?;
        let renderer = if matches!(operation, SceneOperation::SetNarration(_)) {
            None
        } else {
            Some(absolute_binary(motion_renderer_path(&self.data_dir)).ok_or_else(unavailable)?)
        };
        let (ffmpeg, ffprobe) = motion_codec_paths(&self.data_dir);
        let ffmpeg = absolute_binary(ffmpeg).ok_or_else(unavailable)?;
        let ffprobe = absolute_binary(ffprobe).ok_or_else(unavailable)?;
        let id = format!("{SCENE_TASK_PREFIX}{}", uuid::Uuid::new_v4().simple());
        let model = saved_model.unwrap_or(fallback_model);
        let provider = match operation {
            SceneOperation::Rewrite(_) => Some(
                self.model_factory
                    .owner_text_provider(
                        owner_id,
                        &tenant,
                        &model,
                        &id,
                        MAX_TOKENS_PER_ROUND as u64,
                    )
                    .map_err(|_| {
                        TaskExecutionFailure::new(
                            StatusCode::SERVICE_UNAVAILABLE,
                            "motion_scene_model_unavailable",
                            "Scene author unavailable",
                            "Configure an available text model for the motion job owner.",
                        )
                    })?,
            ),
            _ => None,
        };
        let task = Arc::new(Task {
            id: id.clone(),
            owner,
            tenant,
            request_id,
            created_at: now_millis(),
            cancel: CancelToken::new(),
            phase: Mutex::new(Phase::Rendering),
            initial_phase: "regen",
        });
        let op = scene_operation_name(&operation);
        let parent_field = if op == "regen" { "regen_of" } else { "edit_of" };
        let mut start = json!({"task_id":id, "scene_id":scene, "op":op});
        start[parent_field] = json!(parent);
        let speech_routes = self.speech_routes.clone();
        let async_runtime = tokio::runtime::Handle::try_current().ok();
        let asset_target = if let SceneOperation::SwapAsset { target, .. } = &operation {
            Some(
                scene_asset_target(&workdir, owner_id, &scene, target.as_deref()).map_err(
                    |error| {
                        TaskExecutionFailure::new(
                            StatusCode::BAD_REQUEST,
                            "invalid_scene_asset",
                            "Invalid scene asset",
                            error.to_string(),
                        )
                    },
                )?,
            )
        } else {
            None
        };
        self.spawn(task, move |worker_task| {
            if let SceneOperation::SetNarration(text) = &operation {
                let duration = revise_narration(
                    &NarrationRevision {
                        job: &workdir,
                        task: &worker_task.id,
                        owner: owner_id,
                        scene: &scene,
                        text,
                        ffmpeg: &ffmpeg,
                        ffprobe: &ffprobe,
                    },
                    &mut |command| {
                        let timeout = if command.get_program() == ffprobe.as_os_str() {
                            FRAME_DEADLINE
                        } else {
                            BURN_DEADLINE
                        };
                        execute_native_program(command, timeout, &worker_task.cancel)
                    },
                    &mut |manifest, text| {
                        film_owner::speak_owned(
                            speech_routes.as_deref(),
                            async_runtime.as_ref(),
                            worker_task,
                            text,
                            manifest["voice"].as_str().unwrap_or_default(),
                            manifest["speed"]
                                .as_f64()
                                .or_else(|| manifest["speed"].as_str()?.parse().ok()),
                        )
                    },
                    || worker_task.begin_publication(),
                )?;
                return Ok(
                    json!({"applied":true,"scene_id":scene,"op":op,"edit_of":parent,
                    "final_path":"final.mp4","duration":duration}),
                );
            }
            let asset = if let (SceneOperation::SwapAsset { query, kind, .. }, Some(target)) =
                (&operation, asset_target)
            {
                let runtime = async_runtime
                    .as_ref()
                    .ok_or_else(|| io::Error::other("motion asset client unavailable"))?;
                let (frame_w, frame_h) = manifest_frame_size(&workdir);
                let media = block_on_provider(
                    runtime,
                    worker_task,
                    tofu_front_host::routes::motion::resolve_replacement_media_for_aspect(
                        speech_routes.as_deref(),
                        worker_task.owner,
                        &worker_task.tenant,
                        query,
                        kind,
                        target.video,
                        frame_w,
                        frame_h,
                    ),
                )?
                .ok_or_else(|| io::Error::other("no verified replacement media was returned"))?;
                Some(SceneAsset {
                    reference: target.reference,
                    query: query.clone(),
                    bytes: media.bytes,
                    suffix: media.suffix,
                    attribution: media.attribution,
                })
            } else {
                None
            };
            let request = SceneRevisionRequest {
                workdir: &workdir,
                attempt_id: &worker_task.id,
                owner_user_id: owner_id,
                scene_id: &scene,
                change: asset
                    .as_ref()
                    .map(SceneChange::SwapAsset)
                    .unwrap_or_else(|| scene_change(&operation)),
                hyperframes: renderer.as_deref().expect("scene render has HyperFrames"),
                ffmpeg: &ffmpeg,
                ffprobe: &ffprobe,
                subtitle_font: "",
            };
            let published = revise_scene_controlled(
                &request,
                &mut |command| {
                    let timeout = if command.get_program() == ffprobe.as_os_str() {
                        FRAME_DEADLINE
                    } else {
                        BURN_DEADLINE
                    };
                    execute_native_program(command, timeout, &worker_task.cancel)
                },
                &mut |input| author_scene(provider.as_deref(), &model, input, &worker_task.cancel),
                || worker_task.cancel.is_cancelled(),
                || worker_task.begin_publication(),
            )?;
            let mut result = json!({"applied":published.applied, "scene_id":scene, "op":op,
                "final_path":"final.mp4", "duration":published.duration});
            result[parent_field] = json!(parent);
            if let Some(version) = published.version {
                result["version"] = json!(version);
            }
            Ok(result)
        })?;
        Ok(start)
    }

    fn start_film(&self, request: StartMotionFilm) -> Result<Value, TaskExecutionFailure> {
        film_owner::start(self, request)
    }

    fn poll(
        &self,
        owner: i64,
        tenant: &str,
        task: &str,
    ) -> Result<SubtitleTaskReplay, TaskExecutionFailure> {
        match self.owned(owner, tenant, task) {
            Ok(task) => Ok(task.replay()),
            Err(not_found) => {
                film_owner::recover(self, owner, tenant, task)?;
                Err(not_found)
            }
        }
    }

    fn abort(&self, owner: i64, tenant: &str, id: &str) -> Result<Value, TaskExecutionFailure> {
        let task = self.owned(owner, tenant, id)?;
        if task.stop() {
            Ok(json!({"task_id": id, "aborted": true}))
        } else {
            Err(TaskExecutionFailure::new(
                StatusCode::CONFLICT,
                "motion_task_not_cancellable",
                "Motion task cannot be cancelled",
                "The motion task is publishing or has already settled.",
            ))
        }
    }
}

impl Drop for MotionSubtitles {
    fn drop(&mut self) {
        let tasks = self
            .tasks
            .get_mut()
            .unwrap_or_else(|error| error.into_inner());
        for worker in tasks.values() {
            worker.task.stop();
        }
        for (_, worker) in tasks.drain() {
            let _ = worker.thread.join();
        }
    }
}

fn evict_expired(tasks: &mut HashMap<String, Worker>) {
    let now = Instant::now();
    tasks.retain(|_, worker| {
        if !worker.thread.is_finished() {
            return true;
        }
        match *lock(&worker.task.phase) {
            Phase::DurablePending => false,
            Phase::Settled { retain_until, .. } => retain_until > now,
            _ => true,
        }
    });
}

fn manifest_frame_size(workdir: &std::path::Path) -> (i64, i64) {
    if !std::fs::symlink_metadata(workdir).is_ok_and(|metadata| metadata.is_dir()) {
        return (0, 0);
    }
    crate::slide_page_inventory::read_regular_nofollow_bounded(
        &workdir.join("job.json"),
        film_owner::SOURCE_BYTES,
    )
    .ok()
    .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
    .map(|m| {
        (
            m["width"].as_i64().unwrap_or(0),
            m["height"].as_i64().unwrap_or(0),
        )
    })
    .unwrap_or((0, 0))
}

fn initial_is_unfinished(workdir: &std::path::Path) -> bool {
    std::fs::symlink_metadata(workdir).is_ok_and(|metadata| metadata.is_dir())
        && crate::slide_page_inventory::read_regular_nofollow_bounded(
            &workdir.join("job.json"),
            film_owner::SOURCE_BYTES,
        )
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .is_some_and(|manifest| matches!(manifest["state"].as_str(), Some("queued" | "running")))
}

fn unavailable() -> TaskExecutionFailure {
    TaskExecutionFailure::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "motion_worker_unavailable",
        "Motion worker unavailable",
        "The motion worker or required media tools are unavailable.",
    )
}

fn scene_change(operation: &SceneOperation) -> SceneChange<'_> {
    match operation {
        SceneOperation::Regenerate
        | SceneOperation::SetNarration(_)
        | SceneOperation::SwapAsset { .. } => SceneChange::Render,
        SceneOperation::Rewrite(instruction) => SceneChange::Rewrite(instruction),
        SceneOperation::Restore(version) => SceneChange::Restore(*version),
    }
}

fn scene_operation_name(operation: &SceneOperation) -> &'static str {
    match operation {
        SceneOperation::Regenerate => "regen",
        SceneOperation::Rewrite(_) => "rewrite",
        SceneOperation::Restore(_) => "revert",
        SceneOperation::SetNarration(_) => "set_narration",
        SceneOperation::SwapAsset { .. } => "swap_asset",
    }
}

fn block_on_provider<T>(
    runtime: &tokio::runtime::Handle,
    task: &Task,
    request: impl std::future::Future<Output = T>,
) -> io::Result<T> {
    let (signal, stopped) = tokio::sync::oneshot::channel();
    let _stop_guard = task.cancel.on_cancel(move || {
        let _ = signal.send(());
    });
    runtime.block_on(async {
        tokio::select! {
            biased;
            _ = stopped => Err(io::Error::new(io::ErrorKind::Interrupted, "motion provider call cancelled")),
            response = request => Ok(response),
        }
    })
}

fn author_scene(
    provider: Option<&dyn ProviderPort>,
    model: &str,
    input: SceneAuthorInput<'_>,
    cancel: &CancelToken,
) -> io::Result<String> {
    let provider = provider.ok_or_else(|| io::Error::other("scene author is unavailable"))?;
    let prompt = ProviderRequest::new(model.to_owned(), vec![
            Message::text(Role::System, "Edit a single HyperFrames composition. Return the complete index.html only. Keep the composition ID, duration, frame size, timeline registration, and local asset references. Keep required captions legible. Apply the requested visual changes and keep external networking out of the composition."),
            Message::text(Role::User, json!({
                "instruction": input.instruction, "storyboard": input.scene, "html": input.current_html,
            }).to_string()),
        ], 1, true);
    match provider.stream(&prompt, &mut |_| {}, cancel) {
        ProviderOutcome::Completed {
            text,
            tool_calls,
            finish_reason,
            ..
        } if tool_calls.is_empty() && matches!(finish_reason.as_str(), "stop" | "end_turn") => {
            let text = text.trim();
            let html = text
                .strip_prefix("\x60\x60\x60html\n")
                .and_then(|body| body.strip_suffix("\x60\x60\x60"))
                .unwrap_or(text);
            Ok(html.to_owned())
        }
        ProviderOutcome::Cancelled { .. } => Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "scene author cancelled",
        )),
        _ => Err(io::Error::other(
            "scene author did not return a complete composition",
        )),
    }
}

fn absolute_binary(path: Option<PathBuf>) -> Option<PathBuf> {
    let path = path?.canonicalize().ok()?;
    let metadata = std::fs::symlink_metadata(&path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o111 == 0 {
            return None;
        }
    }
    metadata.is_file().then_some(path)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

fn now_millis() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attempt() -> Task {
        Task {
            id: "subtitle-attempt".into(),
            owner: 1,
            tenant: String::new(),
            request_id: "request".into(),
            created_at: 1000,
            cancel: CancelToken::new(),
            phase: Mutex::new(Phase::Rendering),
            initial_phase: "burn_in",
        }
    }

    #[test]
    fn abort_and_durable_publication_have_one_winner() {
        let aborted = attempt();
        assert!(aborted.stop());
        assert!(!aborted.begin_publication());
        assert!(aborted.cancel.is_cancelled());

        let publishes = attempt();
        assert!(publishes.begin_publication());
        assert!(!publishes.stop());
        assert!(!publishes.cancel.is_cancelled());
    }

    #[test]
    fn a_stopped_attempt_cannot_settle_as_an_unchanged_success() {
        let attempt = attempt();
        assert!(attempt.stop());
        attempt.settle(Ok(json!({"applied": false})), &PushHub::new());
        let replay = attempt.replay();
        assert_eq!(replay.status, "aborted");
        assert!(replay.result.is_none());
    }

    #[test]
    fn foreign_initial_worker_leaves_verdict_to_durable_replay() {
        let mut task = attempt();
        task.id = format!("{INITIAL_TASK_PREFIX}{}", "a".repeat(64));
        task.settle(
            Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "durable writer is live",
            )),
            &PushHub::new(),
        );
        assert!(matches!(*lock(&task.phase), Phase::DurablePending));
        assert!(!task.stop());
    }

    #[cfg(unix)]
    #[test]
    fn initial_manifest_helpers_reject_symlinks_and_oversized_files() {
        use crate::execution_host::NativeEngineConfig;
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().expect("tempdir");
        let real_dir = root.path().join("real-initial");
        std::fs::create_dir_all(&real_dir).unwrap();
        std::fs::write(
            real_dir.join("job.json"),
            r#"{"state":"running","tenant_id":17}"#,
        )
        .unwrap();
        let link_dir = root.path().join("link-initial");
        symlink(&real_dir, &link_dir).unwrap();
        assert!(!initial_is_unfinished(&link_dir));

        let huge_dir = root.path().join("huge-initial");
        std::fs::create_dir_all(&huge_dir).unwrap();
        let mut padded = br#"{"state":"running","tenant_id":17}"#.to_vec();
        padded.resize((film_owner::SOURCE_BYTES as usize) + 1, b' ');
        std::fs::write(huge_dir.join("job.json"), &padded).unwrap();
        assert!(!initial_is_unfinished(&huge_dir));

        let mut runtime = MotionSubtitles::new(
            root.path().to_path_buf(),
            Arc::new(PushHub::new()),
            Arc::new(NativeEnginePortsFactory::new(NativeEngineConfig::default())),
            None,
        );
        runtime.selected_tenant = Some(17);
        let parent = format!("{INITIAL_TASK_PREFIX}abc123");
        assert!(runtime
            .check_parent_scope(7, &parent, "17", &huge_dir)
            .is_err());

        let sized_dir = root.path().join("sized");
        std::fs::create_dir_all(&sized_dir).unwrap();
        let real_sized = root.path().join("real-sized.json");
        std::fs::write(&real_sized, r#"{"width":1080,"height":1920}"#).unwrap();
        symlink(&real_sized, sized_dir.join("job.json")).unwrap();
        assert_eq!(manifest_frame_size(&sized_dir), (0, 0));
        std::fs::remove_file(sized_dir.join("job.json")).unwrap();
        std::fs::copy(&real_sized, sized_dir.join("job.json")).unwrap();
        assert_eq!(manifest_frame_size(&sized_dir), (1080, 1920));
    }
}
