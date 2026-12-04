//! Process-local terminal replay for deterministic orchestration runs.

use super::*;
use crate::routes::tasks::{
    project_bounded_replay_payload, safe_replay_cursor, TASK_REPLAY_FORMAT,
};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub(super) const ID_PREFIX: &str = "orch_live_";
// Retains the original orchestration-run TaskRuntime replay window.
const RETENTION: Duration = Duration::from_secs(3600);
const PUSH_CHANNEL: &str = "orchestration";

struct CompletedRun {
    owner: i64,
    tenant: String,
    events: [Value; 3],
    result: Value,
    request_id: String,
    finished_ms: i64,
}

#[derive(Default)]
struct ReplayState {
    runs: HashMap<String, Arc<CompletedRun>>,
    expirations: VecDeque<(Instant, String)>,
}

#[derive(Default)]
pub(crate) struct CompletedReplays(Mutex<ReplayState>);

impl ReplayState {
    fn evict_expired(&mut self, now: Instant) {
        while self
            .expirations
            .front()
            .is_some_and(|(until, _)| *until <= now)
        {
            let (_, id) = self.expirations.pop_front().expect("checked expiry");
            self.runs.remove(&id);
        }
    }
}

impl CompletedReplays {
    fn insert(&self, id: &str, run: Arc<CompletedRun>) {
        let mut state = self.0.lock().unwrap_or_else(|error| error.into_inner());
        let now = Instant::now();
        state.evict_expired(now);
        state.runs.insert(id.to_owned(), run);
        state
            .expirations
            .push_back((now + RETENTION, id.to_owned()));
    }

    fn get(&self, id: &str, owner: i64, tenant: &str) -> Option<Arc<CompletedRun>> {
        let mut state = self.0.lock().unwrap_or_else(|error| error.into_inner());
        state.evict_expired(Instant::now());
        state
            .runs
            .get(id)
            .filter(|run| run.owner == owner && run.tenant == tenant)
            .cloned()
    }
}

pub(super) fn publish(
    routes: &NativeRoutes,
    owner: i64,
    tenant: &str,
    task_id: &str,
    request_id: &str,
    result: Value,
    [start, finish]: [Value; 2],
) {
    let mut events = [
        start,
        finish,
        json!({"type":"done","status":"done","workerActive":false,"result":result}),
    ];
    for (seq, event) in events.iter_mut().enumerate() {
        event["seq"] = json!(seq);
        event["taskId"] = json!(task_id);
        event["requestId"] = json!(request_id);
    }
    let run = Arc::new(CompletedRun {
        owner,
        tenant: tenant.to_owned(),
        events,
        result,
        request_id: request_id.to_owned(),
        finished_ms: now_millis(),
    });
    routes
        .orchestration_replay
        .insert(task_id, Arc::clone(&run));
    if let Some(hub) = routes.push_hub() {
        for event in &run.events {
            let mut push = event.clone();
            push["channel"] = json!(PUSH_CHANNEL);
            hub.deliver(
                PUSH_CHANNEL,
                task_id,
                &owner.to_string(),
                None,
                Arc::from(push.to_string()),
            );
        }
    }
}

pub(crate) fn poll_completed(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let (id, abort) = match *method {
        Method::GET | Method::HEAD => (
            path.strip_prefix("/api/v4/orchestrations/run/poll/")?,
            false,
        ),
        Method::POST => (
            path.strip_prefix("/api/v4/orchestrations/run/abort/")?,
            true,
        ),
        _ => return None,
    };
    if id.contains('/') {
        return None;
    }
    let id = percent_decode_segment(id)?;
    id.strip_prefix(ID_PREFIX)?;
    let Some(owner) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let run = routes
        .orchestration_replay
        .get(&id, owner, &tenant_id_str(principal));
    if abort {
        return Some(crate::routes::orchestrations::completed_live_abort(
            method,
            &id,
            run.is_some(),
            request_id,
        ));
    }
    let Some(run) = run else {
        return Some(v4_not_found(method, "not_found", path, request_id));
    };
    let requested = safe_replay_cursor(query);
    let next = run.events.len() as i64;
    let effective = requested.min(next);
    let data = json!({
        "format":TASK_REPLAY_FORMAT,
        "events":run.events[effective as usize..],
        "next_cursor":next,
        "status":"done",
        "done":true,
        "cursor":{"requested":requested,"next":next,"reset":requested != effective},
        "taskId":id,
        "requestId":run.request_id,
        "createdAt":run.finished_ms,
        "updatedAt":run.finished_ms,
        "finishedAt":run.finished_ms,
        "workerActive":false,
        "result":run.result,
    });
    let page = project_bounded_replay_payload(data.as_object().expect("replay object"));
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &Value::Object(page),
        request_id,
    ))
}
