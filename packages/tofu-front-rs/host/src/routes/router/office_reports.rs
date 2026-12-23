//! API-host projection of durable Coordinator report and board commits for Office sockets.

use super::{read_office_facts, NativeRoutes, OfficeProjection};
use crate::conversation_sse::ConversationSse;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use tokio::sync::Mutex as AsyncMutex;

const CHANNEL: &str = "office";
const TASK: &str = "__office__";
const BUSY: &str = "busy";
const REPORTS: &str = "coordinator_reports";
const DECISIONS: &str = "decisions";
const DOCUMENTS: &str = "documents";
const BOARDS: &str = "coordinator_boards";
const ALARMS: &str = "alarms";

struct Baseline {
    stream: String,
    sequence: u64,
    projection: OfficeProjection,
    /// Owner invalidation sequence captured BEFORE the `read_office_facts`
    /// that produced `projection`. `Some(seq)` means this baseline is clean as
    /// long as the commit watch stays live and the owner's invalidation counter
    /// has not advanced past `seq`.
    clean_seq: Option<u64>,
}

#[derive(Default)]
struct Feed {
    owners: BTreeMap<i64, Arc<AsyncMutex<Option<Baseline>>>>,
    pending: BTreeSet<i64>,
    /// Monotonic exact invalidation counter per owner (bumped on every
    /// commit-watch scope notice and every Office-affecting native command).
    owner_seq: BTreeMap<i64, u64>,
    /// Conversations observed in `scopes` for an owner whose latest
    /// `read_office_facts` proved they are NOT Office-tracked conversations
    /// (neither bound coordinators/Watchdog, assigned Workers, nor live busy/alarm
    /// conversations). Avoids full-owner Office fan-out storms during unrelated
    /// personal chat streaming, while preserving 100% of Worker & Coordinator
    /// lifecycle notifications and clearing on global (`None`) invalidations.
    non_office_convs: BTreeMap<i64, BTreeSet<String>>,
    /// Triggering conversation IDs queued for the next owner refresh so any
    /// non-office conversation can be classified once.
    pending_convs: BTreeMap<i64, BTreeSet<String>>,
    running: bool,
}

#[derive(Default)]
pub(in crate::routes) struct OfficeReports {
    feed: Mutex<Feed>,
    watch: OnceLock<Weak<ConversationSse>>,
}

impl OfficeReports {
    pub(in crate::routes) fn observe(
        &self,
        routes: &Arc<NativeRoutes>,
        sse: &Arc<ConversationSse>,
    ) {
        if self.watch.set(Arc::downgrade(sse)).is_err() {
            return;
        }
        let routes = Arc::downgrade(routes);
        sse.broker().add_scope_listener(Arc::new(move |scopes| {
            if let Some(routes) = routes.upgrade() {
                routes.office_reports.schedule(&routes, scopes);
                // Also nudge any client subscribed to owner-wide attention updates.
                if let Some(hub) = routes.push_hub() {
                    if let Some(scopes) = scopes {
                        let mut seen = std::collections::BTreeSet::new();
                        for (owner, _) in scopes {
                            if seen.insert(*owner)
                                && hub.has_subscriber("notify", "__attention__", &owner.to_string())
                            {
                                routes.notify_attention_changed(*owner, "scope_commit");
                            }
                        }
                    }
                }
            }
        }));
    }

    fn subscribed(routes: &NativeRoutes, owner: i64) -> bool {
        routes
            .push_hub()
            .is_some_and(|hub| hub.has_subscriber(CHANNEL, TASK, &owner.to_string()))
    }

    pub(in crate::routes) fn invalidate(&self, owner: Option<i64>) {
        let mut feed = self.feed.lock().unwrap_or_else(|e| e.into_inner());
        match owner {
            Some(owner) => {
                let seq = feed.owner_seq.entry(owner).or_insert(0);
                *seq = seq.saturating_add(1);
                feed.non_office_convs.remove(&owner);
            }
            None => {
                feed.non_office_convs.clear();
                let owners: Vec<i64> = feed.owners.keys().copied().collect();
                for owner in owners {
                    let seq = feed.owner_seq.entry(owner).or_insert(0);
                    *seq = seq.saturating_add(1);
                }
            }
        }
    }

    fn schedule(&self, routes: &Arc<NativeRoutes>, scopes: Option<&[(i64, String)]>) {
        let mut feed = self.feed.lock().unwrap_or_else(|e| e.into_inner());
        match scopes {
            Some(scopes) => {
                for (owner, conv_id) in scopes {
                    if !feed.owners.contains_key(owner) {
                        continue;
                    }
                    // Always bump the owner's snapshot invalidation sequence so
                    // `snapshot()` never serves stale busy/report/board facts
                    // after any committed conversation/turn change.
                    let seq = feed.owner_seq.entry(*owner).or_insert(0);
                    *seq = seq.saturating_add(1);
                    if !Self::subscribed(routes, *owner) {
                        continue;
                    }
                    if !conv_id.is_empty()
                        && feed
                            .non_office_convs
                            .get(owner)
                            .is_some_and(|ignored| ignored.contains(conv_id))
                    {
                        continue;
                    }
                    feed.pending.insert(*owner);
                    if !conv_id.is_empty() {
                        feed.pending_convs
                            .entry(*owner)
                            .or_default()
                            .insert(conv_id.clone());
                    }
                }
            }
            None => {
                // Global/record-level invalidation (including binding & assignment writes):
                // clear negative caches so any newly bound coordinator or delegated Worker is picked up.
                feed.non_office_convs.clear();
                let owners: Vec<i64> = feed.owners.keys().copied().collect();
                for owner in owners {
                    let seq = feed.owner_seq.entry(owner).or_insert(0);
                    *seq = seq.saturating_add(1);
                    if Self::subscribed(routes, owner) {
                        feed.pending.insert(owner);
                    }
                }
            }
        }
        if feed.running || feed.pending.is_empty() {
            return;
        }
        feed.running = true;
        drop(feed);
        let routes = routes.clone();
        crate::spawn_task(async move {
            loop {
                let (owner, entry, triggered_convs, captured_seq) = {
                    let mut feed = routes
                        .office_reports
                        .feed
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    let Some(owner) = feed.pending.pop_first() else {
                        feed.running = false;
                        return;
                    };
                    let triggered_convs = feed.pending_convs.remove(&owner).unwrap_or_default();
                    let Some(entry) = feed.owners.get(&owner).cloned() else {
                        continue;
                    };
                    let seq = feed.owner_seq.get(&owner).copied().unwrap_or(0);
                    (owner, entry, triggered_convs, seq)
                };
                let mut baseline = entry.lock().await;
                if let Some(baseline) = baseline
                    .as_mut()
                    .filter(|_| Self::subscribed(&routes, owner))
                {
                    let watch_live = routes
                        .office_reports
                        .watch
                        .get()
                        .and_then(Weak::upgrade)
                        .is_some_and(|sse| sse.is_watch_connected());
                    if let Ok(projection) = read_office_facts(&routes, owner).await {
                        {
                            let mut feed = routes
                                .office_reports
                                .feed
                                .lock()
                                .unwrap_or_else(|e| e.into_inner());
                            let ignored = feed.non_office_convs.entry(owner).or_default();
                            for conv_id in projection.all_tracked_convs() {
                                ignored.remove(conv_id);
                            }
                            for conv_id in baseline.projection.all_tracked_convs() {
                                ignored.remove(conv_id);
                            }
                            for conv_id in triggered_convs {
                                if !projection.is_tracked(&conv_id)
                                    && !baseline.projection.is_tracked(&conv_id)
                                {
                                    ignored.insert(conv_id);
                                }
                            }
                        }
                        if Self::subscribed(&routes, owner) {
                            baseline.commit(&routes, owner, projection);
                            baseline.clean_seq = watch_live.then_some(captured_seq);
                        }
                    }
                }
            }
        });
    }

    pub(super) async fn snapshot(
        &self,
        routes: &NativeRoutes,
        owner: i64,
    ) -> Result<Value, super::RouteStorageError> {
        let entry = self
            .feed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .owners
            .entry(owner)
            .or_default()
            .clone();
        let mut baseline = entry.lock().await;
        let sse_opt = self.watch.get().and_then(Weak::upgrade);
        if let Some(sse) = &sse_opt {
            sse.ensure_watch_started();
        }
        let watch_live = sse_opt.is_some_and(|sse| sse.is_watch_connected());
        let (observed_seq, is_pending) = {
            let feed = self.feed.lock().unwrap_or_else(|e| e.into_inner());
            (
                feed.owner_seq.get(&owner).copied().unwrap_or(0),
                feed.pending.contains(&owner),
            )
        };
        // Fast path: reuse an already-built clean Baseline when the live commit
        // watch is connected and no invalidation has arrived since it was built.
        // Eliminates the redundant post-lock full scan on concurrent/push-warm reads.
        let can_reuse = watch_live
            && !is_pending
            && baseline
                .as_ref()
                .is_some_and(|b| b.clean_seq == Some(observed_seq));
        if !can_reuse {
            let projection = read_office_facts(routes, owner).await?;
            {
                let mut feed = self.feed.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(ignored) = feed.non_office_convs.get_mut(&owner) {
                    for conv_id in projection.all_tracked_convs() {
                        ignored.remove(conv_id);
                    }
                }
            }
            let clean_seq = watch_live.then_some(observed_seq);
            if let Some(baseline) = baseline.as_mut() {
                baseline.commit(routes, owner, projection);
                baseline.clean_seq = clean_seq;
            } else {
                *baseline = Some(Baseline {
                    stream: super::random_hex(16).map_err(|_| {
                        super::RouteStorageError::new(
                            "internal_error",
                            "Cannot create an Office stream identifier",
                            false,
                            None,
                            None,
                        )
                    })?,
                    sequence: 0,
                    projection,
                    clean_seq,
                });
            }
        }
        let baseline = baseline.as_ref().expect("initialized Office baseline");
        let p = &baseline.projection;
        let facts: Vec<&Value> = p
            .busy
            .facts
            .values()
            .chain(p.boards.facts.values())
            .chain(p.reports.facts.values())
            .chain(p.decisions.facts.values())
            .chain(p.documents.facts.values())
            .chain(p.alarms.facts.values())
            .collect();
        Ok(json!({
            "contract": "tofu.office-facts/v1",
            "streamId": baseline.stream,
            "seq": baseline.sequence,
            "facts": facts,
            "coverage": {
                "busy": p.busy.coverage,
                "reports": p.reports.coverage,
                "decisions": p.decisions.coverage,
                "documents": p.documents.coverage,
                "boards": p.boards.coverage,
                "alarms": p.alarms.coverage,
            }
        }))
    }
}

impl Baseline {
    fn commit(&mut self, routes: &NativeRoutes, owner: i64, mut next: OfficeProjection) {
        let old = &self.projection;
        let busy_available = next.busy.coverage != "unavailable";
        let reports_available = next.reports.coverage != "unavailable";
        let decisions_available = next.decisions.coverage != "unavailable";
        let documents_available = next.documents.coverage != "unavailable";
        let boards_available = next.boards.coverage != "unavailable";
        let alarms_available = next.alarms.coverage != "unavailable";
        let mut groups = Map::new();
        if busy_available {
            groups.insert(BUSY.into(), json!(next.busy.facts));
        }
        if reports_available {
            groups.insert(REPORTS.into(), json!(next.reports.facts));
        }
        if decisions_available {
            groups.insert(DECISIONS.into(), json!(next.decisions.facts));
        }
        if documents_available {
            groups.insert(DOCUMENTS.into(), json!(next.documents.facts));
        }
        if boards_available {
            groups.insert(BOARDS.into(), json!(next.boards.facts));
        }
        if alarms_available {
            groups.insert(ALARMS.into(), json!(next.alarms.facts));
        }
        let mut current: BTreeMap<_, _> = old
            .busy
            .facts
            .iter()
            .chain(&old.reports.facts)
            .chain(&old.decisions.facts)
            .chain(&old.documents.facts)
            .chain(&old.boards.facts)
            .chain(&old.alarms.facts)
            .collect();
        if boards_available {
            // An identical wire revision in a new binding still means the board changed.
            for (key, binding) in &next.board_bindings {
                if old
                    .board_bindings
                    .get(key)
                    .is_some_and(|previous| previous != binding)
                {
                    current.remove(key);
                }
            }
        }
        let result = tofu_channels_router::router::office_facts::commit_diff(&json!({
            "facts": current,
            "groups_index": {
                (BUSY): old.busy.facts.keys().collect::<Vec<_>>(),
                (REPORTS): old.reports.facts.keys().collect::<Vec<_>>(),
                (DECISIONS): old.decisions.facts.keys().collect::<Vec<_>>(),
                (DOCUMENTS): old.documents.facts.keys().collect::<Vec<_>>(),
                (BOARDS): old.boards.facts.keys().collect::<Vec<_>>(),
                (ALARMS): old.alarms.facts.keys().collect::<Vec<_>>(),
            },
            "groups": groups,
        }));
        if !busy_available {
            std::mem::swap(&mut next.busy.facts, &mut self.projection.busy.facts);
        }
        if !reports_available {
            std::mem::swap(&mut next.reports.facts, &mut self.projection.reports.facts);
        }
        if !decisions_available {
            std::mem::swap(
                &mut next.decisions.facts,
                &mut self.projection.decisions.facts,
            );
        }
        if !documents_available {
            std::mem::swap(
                &mut next.documents.facts,
                &mut self.projection.documents.facts,
            );
        }
        if !boards_available {
            std::mem::swap(&mut next.boards.facts, &mut self.projection.boards.facts);
            std::mem::swap(
                &mut next.board_bindings,
                &mut self.projection.board_bindings,
            );
        }
        if !alarms_available {
            std::mem::swap(&mut next.alarms.facts, &mut self.projection.alarms.facts);
        }
        self.projection = next;
        let Some(hub) = routes.push_hub() else {
            return;
        };
        if !OfficeReports::subscribed(routes, owner) {
            return;
        }
        let Some(changes) = result["changes"].as_array() else {
            return;
        };
        for change in changes {
            let Some(mut frame) = change[1].as_object().cloned() else {
                continue;
            };
            self.sequence += 1;
            frame.extend([
                ("type".into(), json!("office.fact")),
                ("channel".into(), json!(CHANNEL)),
                ("taskId".into(), json!(TASK)),
                ("userId".into(), json!(owner)),
                ("streamId".into(), json!(self.stream)),
                ("seq".into(), json!(self.sequence)),
                ("state".into(), change[0].clone()),
            ]);
            hub.deliver(
                CHANNEL,
                TASK,
                &owner.to_string(),
                None,
                Arc::from(Value::Object(frame).to_string()),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::push::client::{Outgoing, PushClient};
    use crate::push::hub::PushHub;
    use crate::routes::router::bindings::{
        COORDINATION_BINDING_NAMESPACE, DISPATCH_CUTOVER_FORMAT,
    };
    use crate::routes::{sha256_hex, ApiStoragePort, RouteStorageError};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    struct OfficeSyncTestStore {
        worker_running: AtomicBool,
        reads: AtomicUsize,
    }

    impl OfficeSyncTestStore {
        fn new(worker_running: bool) -> Arc<Self> {
            Arc::new(Self {
                worker_running: AtomicBool::new(worker_running),
                reads: AtomicUsize::new(0),
            })
        }
    }

    impl ApiStoragePort for OfficeSyncTestStore {
        fn query(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            let proj = "/workspace/demo";
            match operation {
                "record.list" => {
                    let ns = payload
                        .get("namespace")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if ns == COORDINATION_BINDING_NAMESPACE {
                        let after = payload
                            .get("after_key")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let key = format!("1:{}", sha256_hex(proj.as_bytes()));
                        if key.as_str() > after {
                            return Ok(json!([{
                                "key": key,
                                "version": 1,
                                "value": {
                                    "user_id": 1,
                                    "projectPath": proj,
                                    "conversationId": "lead-demo"
                                }
                            }]));
                        }
                    }
                    Ok(Value::Array(Vec::new()))
                }
                "conversation.get" => {
                    let cid = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
                    if cid == "lead-demo" {
                        return Ok(json!({
                            "metadata": {
                                "id": "lead-demo",
                                "settings": { "projectPath": proj }
                            }
                        }));
                    }
                    Ok(Value::Null)
                }
                "project.dispatch.get" => {
                    let col = payload
                        .get("collection")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if col == "head" {
                        return Ok(json!({
                            "value": {
                                "format": "tofu.project-dispatch.storage/v2",
                                "owner": 1,
                                "projectPath": proj,
                                "state": {
                                    "format": DISPATCH_CUTOVER_FORMAT,
                                    "phase": "ready"
                                }
                            }
                        }));
                    }
                    if col == "assignments" {
                        let id_hash = payload.get("id").and_then(Value::as_str).unwrap_or("");
                        let mk = |aid: &str, recipient: &str, status: &str| {
                            json!({
                                "value": {
                                    "record": {
                                        "id": aid,
                                        "grant": { "owner": 1, "revision": 1 },
                                        "request": {
                                            "coordinatorId": "lead-demo",
                                            "recipientId": recipient
                                        },
                                        "execution": {
                                            "status": status
                                        }
                                    }
                                }
                            })
                        };
                        if id_hash == sha256_hex(b"asgn-run") {
                            return Ok(mk("asgn-run", "worker-run", "running"));
                        }
                        if id_hash == sha256_hex(b"asgn-queued") {
                            return Ok(mk("asgn-queued", "worker-queued", "queued"));
                        }
                        if id_hash == sha256_hex(b"asgn-susp") {
                            return Ok(mk("asgn-susp", "worker-susp", "blocked"));
                        }
                    }
                    Ok(Value::Null)
                }
                "project.dispatch.list" => Ok(json!([
                    { "key": "assignments:order:3", "value": { "id": "asgn-run" } },
                    { "key": "assignments:order:2", "value": { "id": "asgn-queued" } },
                    { "key": "assignments:order:1", "value": { "id": "asgn-susp" } }
                ])),
                "worker_job.active.list" => {
                    let mut jobs = vec![
                        json!({
                            "user_id": 1,
                            "conversation_id": "worker-queued",
                            "task_id": "conversation-attempt:att-queued",
                            "status": "queued"
                        }),
                        json!({
                            "user_id": 1,
                            "conversation_id": "worker-susp",
                            "task_id": "conversation-attempt:att-susp",
                            "status": "suspended"
                        }),
                    ];
                    if self.worker_running.load(Ordering::SeqCst) {
                        // Brand-new attempt ID not yet stamped onto the assignment row:
                        // placement must still attach coordinatorId & projectPath via placements_by_conv.
                        jobs.push(json!({
                            "user_id": 1,
                            "conversation_id": "worker-run",
                            "task_id": "conversation-attempt:att-fresh",
                            "status": "running"
                        }));
                    }
                    Ok(Value::Array(jobs))
                }
                _ => Ok(Value::Null),
            }
        }

        fn command(
            &self,
            _operation: &str,
            _payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            Ok(Value::Null)
        }
    }

    #[tokio::test]
    async fn office_facts_filters_non_running_worker_jobs_and_attaches_worker_placements() {
        let store = OfficeSyncTestStore::new(true);
        let routes = NativeRoutes::with_store(store);
        let proj = read_office_facts(&routes, 1).await.expect("office facts");

        // Only genuinely running jobs become `busy`; queued and suspended jobs are excluded.
        assert_eq!(proj.busy.facts.len(), 1);
        let busy_fact = proj.busy.facts.values().next().expect("running busy fact");
        assert_eq!(busy_fact["conversationId"], "worker-run");
        assert_eq!(busy_fact["coordinatorId"], "lead-demo");
        assert_eq!(busy_fact["projectPath"], "/workspace/demo");
        assert_eq!(busy_fact["assignmentId"], "asgn-run");

        // All assigned Workers remain tracked alongside coordinators.
        assert!(proj.is_tracked("lead-demo"));
        assert!(proj.is_tracked("worker-run"));
        assert!(proj.is_tracked("worker-queued"));
        assert!(proj.is_tracked("worker-susp"));
        assert!(!proj.is_tracked("personal-chat"));
    }

    #[tokio::test]
    async fn office_reports_never_blacklists_worker_scope_notifications() {
        let store = OfficeSyncTestStore::new(true);
        let hub = Arc::new(PushHub::new());
        let client = Arc::new(PushClient::new("1".into(), String::new(), 64));
        let sid = hub.register(Arc::clone(&client), hub.generation()).unwrap();
        hub.subscribe(sid, CHANNEL, TASK);
        let routes = NativeRoutes::with_store(store.clone()).with_push_hub(hub);

        // Initial snapshot seeds baseline with worker-run busy.
        let snap = routes
            .office_reports
            .snapshot(&routes, 1)
            .await
            .expect("snapshot");
        let facts = snap["facts"].as_array().expect("facts array");
        assert!(facts
            .iter()
            .any(|f| f["fact"] == "busy" && f["conversationId"] == "worker-run"));

        // First scope notification contains both a Worker and an unrelated personal chat.
        routes.office_reports.schedule(
            &routes,
            Some(&[
                (1, "worker-run".to_owned()),
                (1, "personal-chat".to_owned()),
            ]),
        );
        for _ in 0..40 {
            let idle = {
                let feed = routes.office_reports.feed.lock().unwrap();
                !feed.running && feed.pending.is_empty()
            };
            if idle {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        {
            let feed = routes.office_reports.feed.lock().unwrap();
            let ignored = feed.non_office_convs.get(&1);
            assert!(ignored.is_some_and(|s| s.contains("personal-chat")));
            assert!(ignored.is_none_or(|s| !s.contains("worker-run")));
        }

        // Unrelated personal chat streaming triggers zero extra storage reads.
        let reads_before_personal = store.reads.load(Ordering::SeqCst);
        routes
            .office_reports
            .schedule(&routes, Some(&[(1, "personal-chat".to_owned())]));
        tokio::time::sleep(Duration::from_millis(15)).await;
        assert_eq!(store.reads.load(Ordering::SeqCst), reads_before_personal);

        // Now worker-run finishes; a second scope notification for worker-run MUST NOT be ignored
        // and MUST emit a `busy` cleared push frame.
        store.worker_running.store(false, Ordering::SeqCst);
        routes
            .office_reports
            .schedule(&routes, Some(&[(1, "worker-run".to_owned())]));
        let mut emitted = Vec::new();
        for _ in 0..60 {
            while let Some(Outgoing::Text(text)) = client.try_next() {
                emitted.push(serde_json::from_str::<Value>(&text).expect("json frame"));
            }
            if emitted
                .iter()
                .any(|f| f["fact"] == "busy" && f["state"] == "cleared")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            emitted.iter().any(|f| f["fact"] == "busy"
                && f["state"] == "cleared"
                && f["conversationId"] == "worker-run"),
            "expected busy cleared push frame for worker-run, got: {emitted:?}"
        );
    }
}
