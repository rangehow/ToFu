//! Live subtitle attempts. The media crate owns durable film publication.

use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use http::StatusCode;
use serde_json::{json, Value};
use tofu_core_rs::engine::{cancel::CancelToken, tools::command::execute_native_program};
use tofu_front_host::routes::{
    execution::TaskExecutionFailure,
    motion::{motion_codec_paths, SubtitleTaskPort, SubtitleTaskReplay, SUBTITLE_TASK_PREFIX},
};
use tofu_front_push::hub::PushHub;
use tofu_media_studio::motion::subtitle_revision::{
    admit_subtitle_revision, revise_subtitles_controlled, SubtitleRevisionRequest,
};

// Retain the original motion TaskRuntime replay window and codec deadlines.
const REPLAY_RETENTION: Duration = Duration::from_secs(3600);
const FRAME_DEADLINE: Duration = Duration::from_secs(120);
const BURN_DEADLINE: Duration = Duration::from_secs(1800);
const OPERATION: &str = "set_subtitle_style";
const CHANNEL: &str = "motion";

pub(crate) struct MotionSubtitles {
    data_dir: PathBuf,
    push: Arc<PushHub>,
    tasks: Mutex<HashMap<String, Worker>>,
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
}

enum Phase {
    Rendering,
    Stopping,
    Publishing,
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
        let mut events = vec![self.event(0, json!({"type":"phase", "phase":"burn_in"}))];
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
            let (status, result, error) = match result {
                Ok(result) => ("done", Some(result), None),
                Err(_) if matches!(*phase, Phase::Stopping) => ("aborted", None, None),
                Err(error) => {
                    let (kind, message) = match error.kind() {
                        io::ErrorKind::AlreadyExists => ("motion_subtitle_source_changed",
                            "The film or its subtitle inputs changed while the revision was running."),
                        io::ErrorKind::TimedOut => ("motion_subtitle_codec_timeout",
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
    pub(crate) fn new(data_dir: PathBuf, push: Arc<PushHub>) -> Self {
        Self {
            data_dir,
            push,
            tasks: Mutex::new(HashMap::new()),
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
        tasks
            .get(task)
            .filter(|worker| worker.task.owner == owner && worker.task.tenant == tenant)
            .map(|worker| Arc::clone(&worker.task))
            .ok_or_else(|| TaskExecutionFailure::not_found(task))
    }
}

impl SubtitleTaskPort for MotionSubtitles {
    fn start(
        &self,
        owner: i64,
        tenant: &str,
        parent: &str,
        style: &Value,
        request_id: &str,
    ) -> Result<Value, TaskExecutionFailure> {
        if owner <= 0
            || parent.is_empty()
            || parent.len() > 64
            || !parent
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
        {
            return Err(TaskExecutionFailure::not_found(parent));
        }
        let workdir = self.data_dir.join("motion_video").join("jobs").join(parent);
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
        });
        let parent = parent.to_owned();
        let start = json!({"task_id":id, "edit_of":parent, "op":OPERATION});
        let style = style.clone();
        let push = Arc::clone(&self.push);
        let worker_task = Arc::clone(&task);
        let thread = thread::Builder::new()
            .name("motion-subtitle-revision".to_owned())
            .spawn(move || {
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
                let result = revise_subtitles_controlled(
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
                });
                worker_task.settle(result, &push);
            })
            .map_err(|_| unavailable())?;
        let mut tasks = lock(&self.tasks);
        evict_expired(&mut tasks);
        tasks.insert(id, Worker { task, thread });
        Ok(start)
    }

    fn poll(
        &self,
        owner: i64,
        tenant: &str,
        task: &str,
    ) -> Result<SubtitleTaskReplay, TaskExecutionFailure> {
        self.owned(owner, tenant, task).map(|task| task.replay())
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
                "The subtitle task is publishing or has already settled.",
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
    tasks.retain(|_, worker| !worker.thread.is_finished() || !matches!(
        *lock(&worker.task.phase), Phase::Settled { retain_until, .. } if retain_until <= now
    ));
}

fn unavailable() -> TaskExecutionFailure {
    TaskExecutionFailure::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "motion_worker_unavailable",
        "Motion worker unavailable",
        "The subtitle worker or required FFmpeg tools are unavailable.",
    )
}

fn absolute_binary(path: Option<PathBuf>) -> Option<PathBuf> {
    let path = path?.canonicalize().ok()?;
    let metadata = std::fs::metadata(&path).ok()?;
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
}
