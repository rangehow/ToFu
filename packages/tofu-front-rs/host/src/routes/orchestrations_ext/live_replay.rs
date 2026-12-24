//! Process-local terminal replay for deterministic orchestration runs.

use super::*;
use crate::routes::tasks::{
    project_bounded_replay_payload, safe_replay_cursor, TASK_REPLAY_FORMAT,
};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

pub(super) const ID_PREFIX: &str = "orch_live_";
// Retains the original orchestration-run TaskRuntime replay window.
const RETENTION: Duration = Duration::from_secs(3600);
pub(super) fn expired(finished_ms: i64) -> bool {
    now_millis().saturating_sub(finished_ms) >= RETENTION.as_millis() as i64
}

const PUSH_CHANNEL: &str = "orchestration";

struct CompletedRun {
    owner: i64,
    tenant: String,
    events: Vec<Value>,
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
pub(crate) struct CompletedReplays {
    terminal: Mutex<ReplayState>,
    process_id: OnceLock<String>,
}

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

fn terminal_status(result: &Value) -> &str {
    result["outcome"]["lifecycle_status"]
        .as_str()
        .unwrap_or("done")
}

impl CompletedReplays {
    pub(super) fn process_id(&self) -> Option<&str> {
        if self.process_id.get().is_none() {
            let id = random_hex(16).ok()?;
            let _ = self.process_id.set(id);
        }
        self.process_id.get().map(String::as_str)
    }

    fn insert(&self, id: &str, run: Arc<CompletedRun>) {
        let mut state = self
            .terminal
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let now = Instant::now();
        state.evict_expired(now);
        state.runs.insert(id.to_owned(), run);
        state
            .expirations
            .push_back((now + RETENTION, id.to_owned()));
    }

    fn get(&self, id: &str, owner: i64, tenant: &str) -> Option<Arc<CompletedRun>> {
        let mut state = self
            .terminal
            .lock()
            .unwrap_or_else(|error| error.into_inner());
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
    mut events: Vec<Value>,
) {
    let status = terminal_status(&result);
    events.push(json!({"type":status,"status":status,"workerActive":false,"result":result}));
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

#[inline(never)]
pub(crate) fn poll_completed<'a>(
    routes: &'a NativeRoutes,
    method: &'a Method,
    path: &'a str,
    query: Option<&'a str>,
    principal: Option<&'a AuthContext>,
    request_id: &'a str,
) -> crate::routes::DispatchFuture<'a> {
    Box::pin(poll_completed_inner(
        routes, method, path, query, principal, request_id,
    ))
}

async fn poll_completed_inner(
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
    let tenant = tenant_id_str(principal);
    if id.starts_with(super::text_role::ID_PREFIX) {
        return Some(
            super::text_role::poll(
                routes,
                method,
                path,
                &id,
                owner,
                &tenant,
                abort,
                safe_replay_cursor(query),
                request_id,
            )
            .await,
        );
    }
    let run = routes.orchestration_replay.get(&id, owner, &tenant);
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
        "status":terminal_status(&run.result),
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
