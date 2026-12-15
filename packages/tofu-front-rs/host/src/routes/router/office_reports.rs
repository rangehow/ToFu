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
    /// `read_office_facts` proved they are NOT bound coordinator conversations.
    /// Avoids full-owner Office fan-out storms during unrelated chat streaming,
    /// while clearing automatically on global (`None`) invalidations or binding changes.
    non_coordinator_convs: BTreeMap<i64, BTreeSet<String>>,
    /// Triggering conversation IDs queued for the next owner refresh so any
    /// non-coordinator conversation can be classified once.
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
                feed.non_coordinator_convs.remove(&owner);
            }
            None => {
                feed.non_coordinator_convs.clear();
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
                            .non_coordinator_convs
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
                // Global/record-level invalidation (including binding writes):
                // clear negative caches so any newly bound coordinator is picked up.
                feed.non_coordinator_convs.clear();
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
                            let ignored = feed.non_coordinator_convs.entry(owner).or_default();
                            for conv_id in &projection.coordinator_convs {
                                ignored.remove(conv_id);
                            }
                            for conv_id in triggered_convs {
                                if !projection.coordinator_convs.contains(&conv_id) {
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
                if let Some(ignored) = feed.non_coordinator_convs.get_mut(&owner) {
                    for conv_id in &projection.coordinator_convs {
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
        let result = tofu_channels_router::router::dispatch(
            "office_facts.commit_diff",
            &json!({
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
            }),
        )
        .expect("Office facts use the shared projection");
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
        for change in result["changes"].as_array().expect("Office fact changes") {
            let mut frame: Map<String, Value> = change[1].as_object().expect("Office fact").clone();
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
