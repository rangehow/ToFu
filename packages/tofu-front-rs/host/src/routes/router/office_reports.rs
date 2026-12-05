//! API-host projection of durable Coordinator report and board commits for Office sockets.

use super::{read_office_facts, NativeRoutes, OfficeProjection};
use crate::conversation_sse::ConversationSse;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use tokio::sync::Mutex as AsyncMutex;

const CHANNEL: &str = "office";
const TASK: &str = "__office__";
const REPORTS: &str = "coordinator_reports";
const BOARDS: &str = "coordinator_boards";

struct Baseline {
    stream: String,
    sequence: u64,
    projection: OfficeProjection,
}

#[derive(Default)]
struct Feed {
    owners: BTreeMap<i64, Arc<AsyncMutex<Option<Baseline>>>>,
    pending: BTreeSet<i64>,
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

    fn schedule(&self, routes: &Arc<NativeRoutes>, scopes: Option<&[(i64, String)]>) {
        let mut feed = self.feed.lock().expect("Office reports feed");
        let owners: BTreeSet<i64> = match scopes {
            Some(scopes) => scopes.iter().map(|(owner, _)| *owner).collect(),
            None => feed.owners.keys().copied().collect(),
        };
        for owner in owners {
            if feed.owners.contains_key(&owner) && Self::subscribed(routes, owner) {
                feed.pending.insert(owner);
            }
        }
        if feed.running || feed.pending.is_empty() {
            return;
        }
        feed.running = true;
        drop(feed);
        let routes = routes.clone();
        tokio::spawn(async move {
            loop {
                let work = {
                    let mut feed = routes
                        .office_reports
                        .feed
                        .lock()
                        .expect("Office reports feed");
                    let Some(owner) = feed.pending.pop_first() else {
                        feed.running = false;
                        return;
                    };
                    (
                        owner,
                        feed.owners
                            .get(&owner)
                            .cloned()
                            .expect("queued Office owner"),
                    )
                };
                let (owner, entry) = work;
                let mut baseline = entry.lock().await;
                if let Some(baseline) = baseline
                    .as_mut()
                    .filter(|_| Self::subscribed(&routes, owner))
                {
                    if let Ok(projection) = read_office_facts(&routes, owner).await {
                        if Self::subscribed(&routes, owner) {
                            baseline.commit(&routes, owner, projection);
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
            .expect("Office reports feed")
            .owners
            .entry(owner)
            .or_default()
            .clone();
        let mut baseline = entry.lock().await;
        if let Some(sse) = self.watch.get().and_then(Weak::upgrade) {
            sse.ensure_watch_started();
        }
        let projection = read_office_facts(routes, owner).await?;
        if let Some(baseline) = baseline.as_mut() {
            baseline.commit(routes, owner, projection);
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
            });
        }
        let baseline = baseline.as_ref().expect("initialized Office baseline");
        Ok(json!({
            "contract": "tofu.office-facts/v1",
            "streamId": baseline.stream,
            "seq": baseline.sequence,
            "facts": baseline.projection.boards.facts.values().chain(baseline.projection.reports.facts.values()).collect::<Vec<_>>(),
            "coverage": {
                "busy": "unsupported",
                "reports": baseline.projection.reports.coverage,
                "decisions": "unsupported",
                "documents": "unsupported",
                "boards": baseline.projection.boards.coverage,
                "alarms": "unsupported",
            }
        }))
    }
}

impl Baseline {
    fn commit(&mut self, routes: &NativeRoutes, owner: i64, mut next: OfficeProjection) {
        let old = &self.projection;
        let reports_available = next.reports.coverage != "unavailable";
        let boards_available = next.boards.coverage != "unavailable";
        let mut groups = Map::new();
        if reports_available {
            groups.insert(REPORTS.into(), json!(next.reports.facts));
        }
        if boards_available {
            groups.insert(BOARDS.into(), json!(next.boards.facts));
        }
        let mut current: BTreeMap<_, _> =
            old.reports.facts.iter().chain(&old.boards.facts).collect();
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
                    (REPORTS): old.reports.facts.keys().collect::<Vec<_>>(),
                    (BOARDS): old.boards.facts.keys().collect::<Vec<_>>(),
                },
                "groups": groups,
            }),
        )
        .expect("Office facts use the shared projection");
        if !reports_available {
            std::mem::swap(&mut next.reports.facts, &mut self.projection.reports.facts);
        }
        if !boards_available {
            std::mem::swap(&mut next.boards.facts, &mut self.projection.boards.facts);
            std::mem::swap(
                &mut next.board_bindings,
                &mut self.projection.board_bindings,
            );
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
