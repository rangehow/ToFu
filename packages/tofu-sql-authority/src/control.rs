//! Commit-owned worker/conversation watch channels and the worker lease
//! clock (`commit_watch`, `worker_control`, `worker_lease_clock`).

use std::collections::{BTreeSet, HashMap};
use std::sync::{Condvar, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value};
use tofu_contracts::swarm_result_watch;

use crate::error::StorageError;
use crate::sync_util::{lock_unpoisoned, wait_timeout_unpoisoned};

pub const WORKER_FORMAT: &str = "tofu.worker-control/v1";
pub const WORKER_WATCH_OPERATION: &str = "worker_control.watch";
pub const CONVERSATION_FORMAT: &str = "tofu.conversation-control/v1";
pub const CONVERSATION_WATCH_OPERATION: &str = "conversation_control.watch";
/// PostgreSQL `LISTEN/NOTIFY` channel used for cross-replica authority wakeups.
pub const PG_NOTIFY_CHANNEL: &str = "tofu_authority_wake_v1";
/// External PostgreSQL protocol limit (`NOTIFY_PAYLOAD_MAX_LENGTH = 8000`)
/// minus framing headroom so every encoded wake payload fits safely.
pub const PG_MAX_NOTIFY_PAYLOAD_BYTES: usize = 7500;

/// A waiter-observed hint: a cancelled task id or an (owner, conversation).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Hint {
    Task(i64, String),
    Conversation(i64, String),
    Swarm(swarm_result_watch::Scope),
}

struct Waiter {
    scope: Option<Hint>,
    observed: BTreeSet<Hint>,
}

struct WatchState {
    epoch: String,
    generations: Vec<(String, u64)>,
    waiters: HashMap<u64, Waiter>,
    next_waiter: u64,
    closed: bool,
}

pub struct CommitWatch {
    state: Mutex<WatchState>,
    condition: Condvar,
    format: &'static str,
    hint_key: &'static str,
    hint_generation: &'static str,
}

fn encode_hints(hints: &BTreeSet<Hint>, worker_owner: Option<i64>) -> Value {
    Value::Array(
        hints
            .iter()
            .filter(|hint| {
                !matches!(hint, Hint::Task(owner, _)
                if worker_owner.is_some_and(|requested| requested != *owner))
            })
            .map(|hint| match hint {
                Hint::Task(_, task) => Value::String(task.clone()),
                Hint::Conversation(owner, conversation) => {
                    let mut entry = Map::new();
                    entry.insert("userId".into(), Value::from(*owner));
                    entry.insert("conversationId".into(), Value::String(conversation.clone()));
                    Value::Object(entry)
                }
                Hint::Swarm(scope) => serde_json::json!(scope),
            })
            .collect(),
    )
}

impl CommitWatch {
    fn new(generations: &[&str], format: &'static str, hint_key: &'static str, hint_generation: &'static str) -> Self {
        Self {
            state: Mutex::new(WatchState {
                epoch: uuid::Uuid::new_v4().to_string(),
                generations: generations.iter().map(|name| ((*name).to_owned(), 0)).collect(),
                waiters: HashMap::new(),
                next_waiter: 0,
                closed: false,
            }),
            condition: Condvar::new(),
            format,
            hint_key,
            hint_generation,
        }
    }

    fn cursor(state: &WatchState) -> Map<String, Value> {
        let mut cursor = Map::new();
        cursor.insert("epoch".into(), Value::String(state.epoch.clone()));
        for (name, generation) in &state.generations {
            cursor.insert(name.clone(), Value::from(*generation));
        }
        cursor
    }

    pub fn publish_changes(&self, changed: &[&str], hints: &BTreeSet<Hint>) {
        if changed.is_empty() {
            return;
        }
        let mut state = lock_unpoisoned(&self.state);
        if state.closed {
            return;
        }
        if state.generations.iter().map(|(_, generation)| *generation).max() == Some(u64::MAX) {
            state.epoch = uuid::Uuid::new_v4().to_string();
            for entry in &mut state.generations {
                entry.1 = 0;
            }
        }
        for (name, generation) in &mut state.generations {
            if changed.contains(&name.as_str()) {
                *generation += 1;
            }
        }
        for waiter in state.waiters.values_mut() {
            waiter
                .observed
                .extend(hints.iter().filter(|hint| waiter.scope.as_ref().is_none_or(|scope| scope == *hint)).cloned());
        }
        self.condition.notify_all();
    }

    pub fn close(&self) {
        lock_unpoisoned(&self.state).closed = true;
        self.condition.notify_all();
    }

    /// Advance the epoch and reset generations so every parked watcher
    /// (including scoped watchers) wakes immediately and re-reads durable state.
    pub fn bump_epoch(&self) {
        let mut state = lock_unpoisoned(&self.state);
        if state.closed {
            return;
        }
        state.epoch = uuid::Uuid::new_v4().to_string();
        for entry in &mut state.generations {
            entry.1 = 0;
        }
        self.condition.notify_all();
    }

    fn valid_cursor(&self, state: &WatchState, cursor: &Value) -> bool {
        let Value::Object(cursor) = cursor else { return false };
        let mut expected: BTreeSet<&str> = state.generations.iter().map(|(name, _)| name.as_str()).collect();
        expected.insert("epoch");
        let actual: BTreeSet<&str> = cursor.keys().map(String::as_str).collect();
        if actual != expected || !cursor["epoch"].is_string() {
            return false;
        }
        state.generations.iter().all(|(name, _)| matches!(&cursor[name], Value::Number(n) if n.as_u64().is_some()))
    }

    pub fn watch(&self, payload: &Value, deadline: Instant) -> Result<Value, StorageError> {
        self.watch_filtered(payload, deadline, None, None)
    }

    pub fn watch_filtered(
        &self,
        payload: &Value,
        deadline: Instant,
        scope: Option<Hint>,
        worker_owner: Option<i64>,
    ) -> Result<Value, StorageError> {
        let invalid_request = || StorageError::protocol("Invalid commit watch request");
        let Value::Object(payload) = payload else { return Err(invalid_request()) };
        if payload.len() != 1 || !payload.contains_key("cursor") {
            return Err(invalid_request());
        }
        let cursor = &payload["cursor"];
        let mut state = lock_unpoisoned(&self.state);
        if !cursor.is_null() && !self.valid_cursor(&state, cursor) {
            return Err(StorageError::protocol("Invalid commit watch cursor"));
        }
        let current = Value::Object(Self::cursor(&state));
        let mut observed: Option<Value> = None;
        if *cursor == current && !state.closed {
            let waiter = state.next_waiter;
            state.next_waiter += 1;
            let scoped = scope.is_some();
            state.waiters.insert(waiter, Waiter { scope, observed: BTreeSet::new() });
            loop {
                let changed = if scoped {
                    cursor["epoch"].as_str() != Some(state.epoch.as_str())
                        || !state.waiters[&waiter].observed.is_empty()
                } else {
                    Value::Object(Self::cursor(&state)) != *cursor
                };
                if state.closed || changed {
                    break;
                }
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                state = wait_timeout_unpoisoned(&self.condition, state, deadline - now).0;
            }
            let hints = state.waiters.remove(&waiter).expect("admitted commit watch").observed;
            if cursor["epoch"].as_str() == Some(state.epoch.as_str()) {
                observed = Some(encode_hints(&hints, worker_owner));
            }
        } else if !cursor.is_null()
            && cursor["epoch"] == current["epoch"]
            && cursor[self.hint_generation] == current[self.hint_generation]
        {
            observed = Some(Value::Array(Vec::new()));
        }
        if state.closed {
            return Err(StorageError::new("database_unavailable", "Commit control closed"));
        }
        let mut result = Map::new();
        result.insert("format".into(), Value::String(self.format.into()));
        result.insert("cursor".into(), Value::Object(Self::cursor(&state)));
        result.insert(self.hint_key.into(), observed.unwrap_or(Value::Null));
        Ok(Value::Object(result))
    }
}

/// The worker channel plus its conversation sibling (`WorkerControl`).
pub struct WorkerControl {
    pub workers: CommitWatch,
    pub conversations: CommitWatch,
    pub swarms: CommitWatch,
}

impl Default for WorkerControl {
    fn default() -> Self {
        Self {
            workers: CommitWatch::new(&["queue", "cancel"], WORKER_FORMAT, "cancelTasks", "cancel"),
            conversations: CommitWatch::new(&["change"], CONVERSATION_FORMAT, "conversations", "change"),
            swarms: CommitWatch::new(&["change"], swarm_result_watch::FORMAT, "results", "change"),
        }
    }
}

impl WorkerControl {
    pub fn publish(
        &self,
        queue_changed: bool,
        cancelled: &BTreeSet<(i64, String)>,
        conversations: &BTreeSet<(i64, String)>,
    ) {
        let mut changed = Vec::new();
        if queue_changed {
            changed.push("queue");
        }
        if !cancelled.is_empty() {
            changed.push("cancel");
        }
        let task_hints = cancelled.iter().cloned().map(|(owner, task)| Hint::Task(owner, task)).collect();
        self.workers.publish_changes(&changed, &task_hints);
        let conversation_hints: BTreeSet<Hint> =
            conversations.iter().map(|(owner, id)| Hint::Conversation(*owner, id.clone())).collect();
        let changed: &[&str] = if conversations.is_empty() { &[] } else { &["change"] };
        self.conversations.publish_changes(changed, &conversation_hints);
    }

    pub fn close(&self) {
        self.workers.close();
        self.conversations.close();
        self.swarms.close();
    }

    pub fn publish_swarm_results(&self, scopes: BTreeSet<swarm_result_watch::Scope>) {
        if !scopes.is_empty() {
            self.swarms.publish_changes(&["change"], &scopes.into_iter().map(Hint::Swarm).collect());
        }
    }

    /// Fan a decoded cross-replica PostgreSQL `NOTIFY` wake into local watch
    /// channels, suppressing self-echoes from the same authority instance.
    pub fn apply_remote_wake(&self, wake: &PgWakePayload, local_origin: &str) -> bool {
        if !local_origin.is_empty() && wake.origin == local_origin {
            return false;
        }
        self.publish(wake.queue_changed, &wake.cancelled_tasks, &wake.conversation_changes);
        if wake.conversation_broadcast {
            self.conversations.bump_epoch();
        }
        self.publish_swarm_results(wake.swarm_result_changes.clone());
        if wake.swarm_broadcast {
            self.swarms.bump_epoch();
        }
        true
    }
}

/// Compact cross-replica wakeup payload carried over PostgreSQL `LISTEN/NOTIFY`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PgWakePayload {
    pub origin: String,
    pub queue_changed: bool,
    pub cancelled_tasks: BTreeSet<(i64, String)>,
    pub conversation_changes: BTreeSet<(i64, String)>,
    pub swarm_result_changes: BTreeSet<swarm_result_watch::Scope>,
    pub conversation_broadcast: bool,
    pub swarm_broadcast: bool,
}

impl PgWakePayload {
    pub fn is_empty(&self) -> bool {
        !self.queue_changed
            && self.cancelled_tasks.is_empty()
            && self.conversation_changes.is_empty()
            && self.swarm_result_changes.is_empty()
            && !self.conversation_broadcast
            && !self.swarm_broadcast
    }

    fn to_compact_json(&self) -> String {
        let mut map = Map::new();
        map.insert("o".into(), Value::String(self.origin.clone()));
        if self.queue_changed {
            map.insert("q".into(), Value::Bool(true));
        }
        if !self.cancelled_tasks.is_empty() {
            map.insert(
                "c".into(),
                Value::Array(
                    self.cancelled_tasks.iter().map(|(owner, task)| serde_json::json!([owner, task])).collect(),
                ),
            );
        }
        if !self.conversation_changes.is_empty() {
            map.insert(
                "v".into(),
                Value::Array(
                    self.conversation_changes.iter().map(|(owner, conv)| serde_json::json!([owner, conv])).collect(),
                ),
            );
        }
        if !self.swarm_result_changes.is_empty() {
            map.insert(
                "s".into(),
                Value::Array(self.swarm_result_changes.iter().map(|scope| serde_json::json!(scope)).collect()),
            );
        }
        if self.conversation_broadcast {
            map.insert("vb".into(), Value::Bool(true));
        }
        if self.swarm_broadcast {
            map.insert("sb".into(), Value::Bool(true));
        }
        Value::Object(map).to_string()
    }
}

/// Encode wakeable transaction hints into one or more PostgreSQL `NOTIFY`
/// payloads, each strictly bounded by [`PG_MAX_NOTIFY_PAYLOAD_BYTES`].
pub fn encode_pg_wake_payloads(
    origin: &str,
    queue_changed: bool,
    cancelled_tasks: &BTreeSet<(i64, String)>,
    conversation_changes: &BTreeSet<(i64, String)>,
    swarm_result_changes: &BTreeSet<swarm_result_watch::Scope>,
) -> Vec<String> {
    let full = PgWakePayload {
        origin: origin.to_owned(),
        queue_changed,
        cancelled_tasks: cancelled_tasks.clone(),
        conversation_changes: conversation_changes.clone(),
        swarm_result_changes: swarm_result_changes.clone(),
        conversation_broadcast: false,
        swarm_broadcast: false,
    };
    if full.is_empty() {
        return Vec::new();
    }
    let encoded = full.to_compact_json();
    if encoded.len() <= PG_MAX_NOTIFY_PAYLOAD_BYTES {
        return vec![encoded];
    }

    // Split large commit hint sets across multiple frames respecting the
    // PostgreSQL 8000-byte protocol limit, falling back to an epoch broadcast
    // only if a single hint alone exceeds the wire limit.
    let mut frames = Vec::new();
    let mut current = PgWakePayload { origin: origin.to_owned(), queue_changed, ..Default::default() };

    let flush = |frames: &mut Vec<String>, current: &mut PgWakePayload| {
        if !current.is_empty() {
            frames.push(current.to_compact_json());
            *current = PgWakePayload { origin: origin.to_owned(), ..Default::default() };
        }
    };

    for item in cancelled_tasks {
        current.cancelled_tasks.insert(item.clone());
        if current.to_compact_json().len() > PG_MAX_NOTIFY_PAYLOAD_BYTES {
            current.cancelled_tasks.remove(item);
            flush(&mut frames, &mut current);
            current.cancelled_tasks.insert(item.clone());
            if current.to_compact_json().len() > PG_MAX_NOTIFY_PAYLOAD_BYTES {
                current.cancelled_tasks.remove(item);
                current.queue_changed = true;
            }
        }
    }
    for item in conversation_changes {
        current.conversation_changes.insert(item.clone());
        if current.to_compact_json().len() > PG_MAX_NOTIFY_PAYLOAD_BYTES {
            current.conversation_changes.remove(item);
            flush(&mut frames, &mut current);
            current.conversation_changes.insert(item.clone());
            if current.to_compact_json().len() > PG_MAX_NOTIFY_PAYLOAD_BYTES {
                current.conversation_changes.remove(item);
                current.conversation_broadcast = true;
            }
        }
    }
    for scope in swarm_result_changes {
        current.swarm_result_changes.insert(scope.clone());
        if current.to_compact_json().len() > PG_MAX_NOTIFY_PAYLOAD_BYTES {
            current.swarm_result_changes.remove(scope);
            flush(&mut frames, &mut current);
            current.swarm_result_changes.insert(scope.clone());
            if current.to_compact_json().len() > PG_MAX_NOTIFY_PAYLOAD_BYTES {
                current.swarm_result_changes.remove(scope);
                current.swarm_broadcast = true;
            }
        }
    }
    flush(&mut frames, &mut current);
    frames
}

/// Decode one PostgreSQL `NOTIFY` payload emitted by [`encode_pg_wake_payloads`].
pub fn decode_pg_wake_payload(raw: &str) -> Option<PgWakePayload> {
    let Value::Object(map) = serde_json::from_str::<Value>(raw).ok()? else {
        return None;
    };
    let origin = map.get("o").and_then(Value::as_str).unwrap_or_default().to_owned();
    let queue_changed = map.get("q").and_then(Value::as_bool).unwrap_or(false);
    let conversation_broadcast = map.get("vb").and_then(Value::as_bool).unwrap_or(false);
    let swarm_broadcast = map.get("sb").and_then(Value::as_bool).unwrap_or(false);
    let mut cancelled_tasks = BTreeSet::new();
    if let Some(items) = map.get("c").and_then(Value::as_array) {
        for item in items {
            if let Some(pair) = item.as_array() {
                if pair.len() == 2 {
                    if let (Some(owner), Some(task)) = (pair[0].as_i64(), pair[1].as_str()) {
                        cancelled_tasks.insert((owner, task.to_owned()));
                    }
                }
            }
        }
    }
    let mut conversation_changes = BTreeSet::new();
    if let Some(items) = map.get("v").and_then(Value::as_array) {
        for item in items {
            if let Some(pair) = item.as_array() {
                if pair.len() == 2 {
                    if let (Some(owner), Some(conv)) = (pair[0].as_i64(), pair[1].as_str()) {
                        conversation_changes.insert((owner, conv.to_owned()));
                    }
                }
            }
        }
    }
    let mut swarm_result_changes = BTreeSet::new();
    if let Some(items) = map.get("s").and_then(Value::as_array) {
        for item in items {
            if let Ok(scope) = serde_json::from_value::<swarm_result_watch::Scope>(item.clone()) {
                if scope.validated() {
                    swarm_result_changes.insert(scope);
                }
            }
        }
    }
    Some(PgWakePayload {
        origin,
        queue_changed,
        cancelled_tasks,
        conversation_changes,
        swarm_result_changes,
        conversation_broadcast,
        swarm_broadcast,
    })
}

/// `WorkerLeaseClock`: advancing lease time owned by one backend lifecycle.
pub struct WorkerLeaseClock {
    origin: Instant,
    offset_ms: Mutex<i64>,
}

fn wall_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

impl Default for WorkerLeaseClock {
    fn default() -> Self {
        Self { origin: Instant::now(), offset_ms: Mutex::new(wall_ms()) }
    }
}

impl WorkerLeaseClock {
    /// `(lease_now_ms, utc_now_ms)`.
    pub fn snapshot(&self) -> (i64, i64) {
        let mut offset = lock_unpoisoned(&self.offset_ms);
        let wall = wall_ms();
        let elapsed = self.origin.elapsed().as_millis() as i64;
        *offset = (*offset).max(wall - elapsed);
        (*offset + elapsed, wall)
    }

    pub fn now_ms(&self) -> i64 {
        self.snapshot().0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::Duration;

    #[test]
    fn scoped_worker_watch_returns_only_cancellations_for_its_owner() {
        let hints = BTreeSet::from([Hint::Task(11, "owned-attempt".into()), Hint::Task(12, "foreign-attempt".into())]);
        assert_eq!(encode_hints(&hints, Some(11)), json!(["owned-attempt"]));
        assert_eq!(encode_hints(&hints, Some(12)), json!(["foreign-attempt"]));
        assert_eq!(encode_hints(&hints, Some(13)), json!([]));
    }

    #[test]
    fn scoped_swarm_result_watch_accepts_only_the_exact_owner_conversation_and_run() {
        let control = WorkerControl::default();
        let run = format!("swarm-run:{}", "a".repeat(64));
        let other_run = format!("swarm-run:{}", "b".repeat(64));
        let scope = swarm_result_watch::Scope::new(11, "conversation", &run).unwrap();
        let first = control.swarms.watch(&json!({"cursor":null}), Instant::now()).unwrap();
        std::thread::scope(|threads| {
            let waiting = threads.spawn(|| {
                control
                    .swarms
                    .watch_filtered(
                        &json!({"cursor":first["cursor"]}),
                        Instant::now() + Duration::from_secs(5),
                        Some(Hint::Swarm(scope.clone())),
                        None,
                    )
                    .unwrap()
            });
            let deadline = Instant::now() + Duration::from_secs(2);
            while control.swarms.state.lock().unwrap().waiters.is_empty() {
                assert!(Instant::now() < deadline, "Swarm watch did not enrol");
                std::thread::yield_now();
            }
            for hint in [
                swarm_result_watch::Scope::new(12, "conversation", &run).unwrap(),
                swarm_result_watch::Scope::new(11, "other-conversation", &run).unwrap(),
                swarm_result_watch::Scope::new(11, "conversation", &other_run).unwrap(),
            ] {
                control.publish_swarm_results(BTreeSet::from([hint]));
                let state = control.swarms.state.lock().unwrap();
                assert!(state.waiters.values().next().unwrap().observed.is_empty());
            }
            control.publish_swarm_results(BTreeSet::from([scope.clone()]));
            assert_eq!(waiting.join().unwrap()["results"], json!([scope]));
        });
    }

    #[test]
    fn pg_wake_payload_roundtrip_self_echo_suppression_and_chunking() {
        let run = format!("swarm-run:{}", "c".repeat(64));
        let scope = swarm_result_watch::Scope::new(7, "conv-pg", &run).unwrap();
        let cancelled = BTreeSet::from([(7, "task-cancel-1".into())]);
        let conversations = BTreeSet::from([(7, "conv-pg".into())]);
        let swarms = BTreeSet::from([scope.clone()]);

        let payloads = encode_pg_wake_payloads("replica-a", true, &cancelled, &conversations, &swarms);
        assert_eq!(payloads.len(), 1);
        assert!(payloads[0].len() <= PG_MAX_NOTIFY_PAYLOAD_BYTES);

        let decoded = decode_pg_wake_payload(&payloads[0]).expect("valid wake payload");
        assert_eq!(decoded.origin, "replica-a");
        assert!(decoded.queue_changed);
        assert_eq!(decoded.cancelled_tasks, cancelled);
        assert_eq!(decoded.conversation_changes, conversations);
        assert_eq!(decoded.swarm_result_changes, swarms);

        // Self-echo is suppressed on replica-a, delivered immediately on replica-b.
        let control_a = WorkerControl::default();
        let cursor_a_before =
            control_a.workers.watch(&json!({"cursor": null}), Instant::now()).unwrap()["cursor"].clone();
        assert!(!control_a.apply_remote_wake(&decoded, "replica-a"));
        let cursor_a_after =
            control_a.workers.watch(&json!({"cursor": null}), Instant::now()).unwrap()["cursor"].clone();
        assert_eq!(cursor_a_before, cursor_a_after);

        let control_b = WorkerControl::default();
        let initial_b = control_b.conversations.watch(&json!({"cursor": null}), Instant::now()).unwrap();
        assert!(control_b.apply_remote_wake(&decoded, "replica-b"));
        let after_b = control_b.conversations.watch(&json!({"cursor": null}), Instant::now()).unwrap();
        assert_ne!(initial_b["cursor"], after_b["cursor"]);

        // Large fanout chunks cleanly within PostgreSQL's 8000-byte NOTIFY protocol limit.
        let many_convs: BTreeSet<(i64, String)> =
            (0..400).map(|i| (7, format!("conversation-long-id-{i:04}"))).collect();
        let chunked = encode_pg_wake_payloads("replica-a", false, &BTreeSet::new(), &many_convs, &BTreeSet::new());
        assert!(chunked.len() > 1);
        let mut reconstructed = BTreeSet::new();
        for frame in &chunked {
            assert!(frame.len() <= PG_MAX_NOTIFY_PAYLOAD_BYTES);
            let part = decode_pg_wake_payload(frame).unwrap();
            reconstructed.extend(part.conversation_changes);
        }
        assert_eq!(reconstructed, many_convs);
    }
}
