//! HTTP seam for the native owner of subtitle revision attempts.

use super::*;
use crate::routes::{
    execution::TaskExecutionFailure,
    tasks::{project_bounded_replay_payload, safe_replay_cursor, TASK_REPLAY_FORMAT},
    v4_json_response, v4_problem_with_code,
};
use http::StatusCode;
use std::sync::Arc;

pub const SUBTITLE_TASK_PREFIX: &str = "motion-subtitles-";
pub const SCENE_TASK_PREFIX: &str = "motion-scene-";
pub const FILM_TASK_PREFIX: &str = "motion-film-";
pub const INITIAL_TASK_PREFIX: &str = "motion-initial-";

pub enum InitialMotionSource {
    InlineSrt(String),
    OwnedSubtitles(PathBuf),
    OwnedStoryboard(PathBuf),
}

pub struct StartInitialVideo {
    pub owner: i64,
    pub tenant: String,
    pub source: InitialMotionSource,
    pub width: i64,
    pub height: i64,
    pub quality: String,
    pub burn_in: bool,
    pub request_id: String,
}

pub enum SceneOperation {
    Regenerate,
    Rewrite(String),
    Restore(u64),
    SetNarration(String),
    SwapAsset {
        query: String,
        kind: String,
        target: Option<String>,
    },
}

pub struct StartSceneRevision {
    pub owner: i64,
    pub tenant: String,
    pub parent: String,
    pub scene: String,
    pub fallback_model: String,
    pub operation: SceneOperation,
    pub request_id: String,
}

pub struct StartMotionFilm {
    pub owner: i64,
    pub tenant: String,
    pub payload: Map<String, Value>,
    pub fallback_model: String,
    pub request_id: String,
}

pub struct SubtitleTaskReplay {
    pub request_id: String,
    pub events: Vec<Value>,
    pub status: &'static str,
    pub created_at: i64,
    pub finished_at: Option<i64>,
    pub result: Option<Value>,
    pub error: Option<Value>,
}

pub trait SubtitleTaskPort: Send + Sync {
    fn start(
        &self,
        owner: i64,
        tenant: &str,
        parent: &str,
        style: &Value,
        request_id: &str,
    ) -> Result<Value, TaskExecutionFailure>;
    fn start_scene(&self, request: StartSceneRevision) -> Result<Value, TaskExecutionFailure>;
    fn start_initial(&self, request: StartInitialVideo) -> Result<Value, TaskExecutionFailure>;
    fn initial_tenant(&self, tenant: &str) -> Option<u64>;
    fn start_film(&self, request: StartMotionFilm) -> Result<Value, TaskExecutionFailure>;
    fn poll(
        &self,
        owner: i64,
        tenant: &str,
        task: &str,
    ) -> Result<SubtitleTaskReplay, TaskExecutionFailure>;
    fn abort(&self, owner: i64, tenant: &str, task: &str) -> Result<Value, TaskExecutionFailure>;
}

pub(super) fn control(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    principal: Option<&AuthContext>,
    owner: i64,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let poll = *method != Method::POST;
    let raw = path.strip_prefix(if poll {
        "/api/v4/motion/videos/poll/"
    } else {
        "/api/v4/motion/videos/abort/"
    })?;
    let task = percent_decode_segment(raw)?;
    let initial = task.starts_with(INITIAL_TASK_PREFIX);
    let film = task.starts_with(FILM_TASK_PREFIX);
    if !valid_motion_job_id(&task)
        || !(initial
            || film
            || task.starts_with(SUBTITLE_TASK_PREFIX)
            || task.starts_with(SCENE_TASK_PREFIX))
    {
        return None;
    }
    let runtime = routes.motion_subtitle_tasks.as_ref()?;
    let tenant = tenant_id_str(principal);
    let result = if poll {
        runtime
            .poll(owner, &tenant, &task)
            .map(|replay| project(&task, safe_replay_cursor(query), replay))
    } else {
        runtime.abort(owner, &tenant, &task)
    };
    // A native initial job can have a durable receipt after the live worker
    // has gone away. The disk reader verifies its own owner and tenant.
    if (initial || film)
        && result
            .as_ref()
            .is_err_and(|error| error.status == StatusCode::NOT_FOUND)
    {
        return None;
    }
    Some(respond(method, path, request_id, result))
}

pub(super) async fn start_initial(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    request: StartInitialVideo,
) -> Option<Response<BoxBody>> {
    let runtime = Arc::clone(routes.motion_subtitle_tasks.as_ref()?);
    let request_id = request.request_id.clone();
    let result = tokio::task::spawn_blocking(move || runtime.start_initial(request))
        .await
        .unwrap_or_else(|_| {
            Err(TaskExecutionFailure::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "motion_worker_unavailable",
                "Motion worker unavailable",
                "The motion worker did not confirm initial video admission.",
            ))
        });
    Some(respond(method, path, &request_id, result))
}

pub(super) async fn start_film(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    request: StartMotionFilm,
) -> Option<Response<BoxBody>> {
    let runtime = Arc::clone(routes.motion_subtitle_tasks.as_ref()?);
    let request_id = request.request_id.clone();
    let result = tokio::task::spawn_blocking(move || runtime.start_film(request))
        .await
        .unwrap_or_else(|_| {
            Err(TaskExecutionFailure::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "motion_worker_unavailable",
                "Motion worker unavailable",
                "The motion film worker did not confirm admission.",
            ))
        });
    Some(respond(method, path, &request_id, result))
}

pub(super) async fn start_scene(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    request: StartSceneRevision,
) -> Option<Response<BoxBody>> {
    let request_id = request.request_id.clone();
    let Some(runtime) = routes.motion_subtitle_tasks.clone() else {
        return Some(respond(
            method,
            path,
            &request_id,
            Err(TaskExecutionFailure::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "motion_worker_unavailable",
                "Motion worker unavailable",
                "The motion scene worker is not configured on this host.",
            )),
        ));
    };
    let result = tokio::task::spawn_blocking(move || runtime.start_scene(request))
        .await
        .unwrap_or_else(|_| {
            Err(TaskExecutionFailure::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "motion_worker_unavailable",
                "Motion worker unavailable",
                "The motion scene worker did not confirm admission.",
            ))
        });
    Some(respond(method, path, &request_id, result))
}

fn project(task: &str, requested: i64, replay: SubtitleTaskReplay) -> Value {
    let next = replay.events.len() as i64;
    let effective = requested.min(next);
    let done = replay.finished_at.is_some();
    let data = json!({
        "format": TASK_REPLAY_FORMAT,
        "taskId": task,
        "requestId": replay.request_id,
        "events": replay.events[effective as usize..],
        "next_cursor": next,
        "cursor": {"requested": requested, "next": next, "reset": requested != effective},
        "status": replay.status,
        "done": done,
        "workerActive": !done,
        "createdAt": replay.created_at,
        "updatedAt": replay.finished_at.unwrap_or(replay.created_at),
        "finishedAt": replay.finished_at,
        "result": replay.result,
        "error": replay.error,
    });
    Value::Object(project_bounded_replay_payload(
        data.as_object().expect("replay object"),
    ))
}

pub(super) fn respond(
    method: &Method,
    path: &str,
    request_id: &str,
    result: Result<Value, TaskExecutionFailure>,
) -> Response<BoxBody> {
    match result {
        Ok(data) => v4_json_response(method, StatusCode::OK, &data, request_id),
        Err(error) => v4_problem_with_code(
            method,
            error.status,
            &error.code,
            &error.detail,
            path,
            request_id,
        ),
    }
}
