//! Owner-scoped exact-invalidation coordination read cache and single-flight
//! coalescer shared across `GET /api/v4/router/office`,
//! `GET /api/v4/project/coordination/summary`,
//! `GET /api/v4/project/coordination/progress`, and `GET /api/v4/attention`.
//!
//! Problem: Cold-booting `#/world` fires `/api/v4/attention`,
//! `/api/v4/router/office`, and `/api/v4/project/coordination/summary` at the
//! same instant, issuing three redundant full scans of the owner's coordination
//! bindings, progress heads, coordinator reports, worker assignments, open
//! questions, active worker jobs, and watchdog signals against storage.
//!
//! Decision: Track a monotonic per-owner invalidation epoch driven directly by
//! the live `ConversationSse` commit-watch scope listener plus native write
//! hooks (`routes.command`, `office_reports.invalidate`,
//! `notify_attention_changed`). Concurrent callers for the same `(owner, epoch)`
//! share one in-flight storage read via `tokio::sync::OnceCell`; completed
//! snapshots are reused across requests ONLY while the commit watch is live and
//! the owner's epoch has not advanced (zero TTLs, zero stale reads, and
//! deterministic pass-through in offline unit tests without a commit watch).

use crate::conversation_sse::ConversationSse;
use crate::routes::{normalize_project_path, projects, router, NativeRoutes, RouteStorageError};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use tokio::sync::OnceCell;

/// Shared owner-scoped storage read bundle consumed by `/api/v4/router/office`,
/// `/api/v4/project/coordination/summary`, and `/api/v4/attention`.
pub(in crate::routes) struct SharedOwnerCoordinationSnapshot {
    pub(in crate::routes) available_bindings: Vec<router::CoordinationBinding>,
    pub(in crate::routes) unavailable_bindings: Vec<router::CoordinationBinding>,
    pub(in crate::routes) had_non_watchdog_binding_err: bool,
    pub(in crate::routes) watchdog_conv_id: String,
    pub(in crate::routes) progress_heads: Vec<Result<Option<Map<String, Value>>, ()>>,
    pub(in crate::routes) report_views: Vec<Result<Value, ()>>,
    pub(in crate::routes) worker_rows: Result<Vec<Value>, RouteStorageError>,
    pub(in crate::routes) questions: Result<Vec<Value>, RouteStorageError>,
    pub(in crate::routes) busy_jobs: Result<Value, RouteStorageError>,
    pub(in crate::routes) watchdog_live_sigs: Result<Vec<Value>, RouteStorageError>,
    pub(in crate::routes) watchdog_open_sigs: Result<Vec<Value>, RouteStorageError>,
    /// Lazily populated once per snapshot on first request by `/router/office`
    /// or `/project/coordination/summary`, so `/attention` never pays for full
    /// dispatch assignment reads while office & summary share one batch RPC.
    dispatch_assignments: OnceCell<Vec<Result<Vec<Value>, RouteStorageError>>>,
}

impl SharedOwnerCoordinationSnapshot {
    pub(in crate::routes) async fn dispatch_assignments(
        &self,
        routes: &NativeRoutes,
        owner: i64,
    ) -> &[Result<Vec<Value>, RouteStorageError>] {
        self.dispatch_assignments
            .get_or_init(|| async {
                let paths: Vec<String> = self
                    .available_bindings
                    .iter()
                    .map(|b| b.project_path.clone())
                    .collect();
                router::read_project_dispatch_assignments_for_office_batch(routes, owner, &paths)
                    .await
            })
            .await
            .as_slice()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(in crate::routes) struct ProgressCacheKey {
    pub(in crate::routes) project_path: String,
    pub(in crate::routes) evidence_allowed: bool,
    pub(in crate::routes) tenant_id: String,
}

type SharedSlotResult = Result<Arc<SharedOwnerCoordinationSnapshot>, RouteStorageError>;
type ValueSlotResult = Result<Arc<Value>, RouteStorageError>;

struct CoalescedEntry<T: ?Sized> {
    cached: Option<(u64, Arc<T>)>,
    inflight: Option<(u64, Arc<OnceCell<Result<Arc<T>, RouteStorageError>>>)>,
}

impl<T: ?Sized> Default for CoalescedEntry<T> {
    fn default() -> Self {
        Self {
            cached: None,
            inflight: None,
        }
    }
}

impl<T: ?Sized> CoalescedEntry<T> {
    fn clear(&mut self) {
        self.cached = None;
        self.inflight = None;
    }
}

struct OwnerState {
    epoch: u64,
    shared: CoalescedEntry<SharedOwnerCoordinationSnapshot>,
    summary: CoalescedEntry<Value>,
    progress: HashMap<ProgressCacheKey, CoalescedEntry<Value>>,
    attention_extra: CoalescedEntry<dyn std::any::Any + Send + Sync>,
}

impl OwnerState {
    fn new(epoch: u64) -> Self {
        Self {
            epoch,
            shared: CoalescedEntry::default(),
            summary: CoalescedEntry::default(),
            progress: HashMap::new(),
            attention_extra: CoalescedEntry::default(),
        }
    }

    fn invalidate(&mut self) {
        self.epoch = self.epoch.saturating_add(1);
        self.shared.clear();
        self.summary.clear();
        self.progress.clear();
        self.attention_extra.clear();
    }
}

struct CacheInner {
    global_epoch: u64,
    owners: HashMap<i64, OwnerState>,
}

impl Default for CacheInner {
    fn default() -> Self {
        Self {
            global_epoch: 1,
            owners: HashMap::new(),
        }
    }
}

#[derive(Default)]
pub(in crate::routes) struct OwnerCoordinationCache {
    inner: Mutex<CacheInner>,
    watch: OnceLock<Weak<ConversationSse>>,
}

impl OwnerCoordinationCache {
    pub(in crate::routes) fn observe(&self, sse: &Arc<ConversationSse>) -> bool {
        self.watch.set(Arc::downgrade(sse)).is_ok()
    }

    pub(in crate::routes) fn invalidate(&self, owner: Option<i64>) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match owner {
            Some(owner_id) if owner_id > 0 => {
                let global = guard.global_epoch;
                let state = guard
                    .owners
                    .entry(owner_id)
                    .or_insert_with(|| OwnerState::new(global));
                state.invalidate();
            }
            _ => {
                guard.global_epoch = guard.global_epoch.saturating_add(1);
                let next_global = guard.global_epoch;
                for state in guard.owners.values_mut() {
                    state.invalidate();
                    if state.epoch < next_global {
                        state.epoch = next_global;
                    }
                }
            }
        }
    }

    pub(in crate::routes) fn invalidate_for_scopes(&self, scopes: Option<&[(i64, String)]>) {
        match scopes {
            Some(scopes) => {
                if scopes.is_empty() {
                    return;
                }
                let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                let global = guard.global_epoch;
                for (owner_id, _) in scopes {
                    if *owner_id <= 0 {
                        continue;
                    }
                    let state = guard
                        .owners
                        .entry(*owner_id)
                        .or_insert_with(|| OwnerState::new(global));
                    state.invalidate();
                }
            }
            None => self.invalidate(None),
        }
    }

    fn watch_live_and_epoch(&self, owner: i64) -> (bool, u64) {
        let sse_opt = self.watch.get().and_then(Weak::upgrade);
        if let Some(sse) = &sse_opt {
            sse.ensure_watch_started();
        }
        let watch_live = sse_opt.is_some_and(|sse| sse.is_watch_connected());
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let global = guard.global_epoch;
        let epoch = guard
            .owners
            .entry(owner)
            .or_insert_with(|| OwnerState::new(global))
            .epoch;
        (watch_live, epoch)
    }

    fn current_epoch(&self, owner: i64) -> u64 {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .owners
            .get(&owner)
            .map_or(guard.global_epoch, |state| state.epoch)
    }

    pub(in crate::routes) async fn shared_snapshot(
        &self,
        routes: &NativeRoutes,
        owner: i64,
    ) -> SharedSlotResult {
        let (watch_live, epoch_before) = self.watch_live_and_epoch(owner);
        let (cell, is_leader) = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let global = guard.global_epoch;
            let state = guard
                .owners
                .entry(owner)
                .or_insert_with(|| OwnerState::new(global));
            if watch_live {
                if let Some((cached_epoch, ref snap)) = state.shared.cached {
                    if cached_epoch == epoch_before {
                        return Ok(Arc::clone(snap));
                    }
                }
            }
            if let Some((flight_epoch, ref existing)) = state.shared.inflight {
                if flight_epoch == epoch_before {
                    (Arc::clone(existing), false)
                } else {
                    let created = Arc::new(OnceCell::new());
                    state.shared.inflight = Some((epoch_before, Arc::clone(&created)));
                    (created, true)
                }
            } else {
                let created = Arc::new(OnceCell::new());
                state.shared.inflight = Some((epoch_before, Arc::clone(&created)));
                (created, true)
            }
        };

        let result = cell
            .get_or_init(|| async { load_shared_snapshot(routes, owner).await.map(Arc::new) })
            .await
            .clone();

        if is_leader {
            let watch_live_after = self
                .watch
                .get()
                .and_then(Weak::upgrade)
                .is_some_and(|sse| sse.is_watch_connected());
            let epoch_after = self.current_epoch(owner);
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(state) = guard.owners.get_mut(&owner) {
                if state
                    .shared
                    .inflight
                    .as_ref()
                    .is_some_and(|(_, active)| Arc::ptr_eq(active, &cell))
                {
                    state.shared.inflight = None;
                }
                if watch_live
                    && watch_live_after
                    && epoch_after == epoch_before
                    && state.epoch == epoch_before
                {
                    if let Ok(ref snap) = result {
                        state.shared.cached = Some((epoch_before, Arc::clone(snap)));
                    }
                }
            }
        }

        result
    }

    pub(in crate::routes) async fn get_or_compute_summary<F, Fut>(
        &self,
        owner: i64,
        compute: F,
    ) -> ValueSlotResult
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<Value, RouteStorageError>>,
    {
        let (watch_live, epoch_before) = self.watch_live_and_epoch(owner);
        let (cell, is_leader) = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let global = guard.global_epoch;
            let state = guard
                .owners
                .entry(owner)
                .or_insert_with(|| OwnerState::new(global));
            if watch_live {
                if let Some((cached_epoch, ref val)) = state.summary.cached {
                    if cached_epoch == epoch_before {
                        return Ok(Arc::clone(val));
                    }
                }
            }
            if let Some((flight_epoch, ref existing)) = state.summary.inflight {
                if flight_epoch == epoch_before {
                    (Arc::clone(existing), false)
                } else {
                    let created = Arc::new(OnceCell::new());
                    state.summary.inflight = Some((epoch_before, Arc::clone(&created)));
                    (created, true)
                }
            } else {
                let created = Arc::new(OnceCell::new());
                state.summary.inflight = Some((epoch_before, Arc::clone(&created)));
                (created, true)
            }
        };

        let result = cell
            .get_or_init(|| async { compute().await.map(Arc::new) })
            .await
            .clone();

        if is_leader {
            let watch_live_after = self
                .watch
                .get()
                .and_then(Weak::upgrade)
                .is_some_and(|sse| sse.is_watch_connected());
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(state) = guard.owners.get_mut(&owner) {
                if state
                    .summary
                    .inflight
                    .as_ref()
                    .is_some_and(|(_, active)| Arc::ptr_eq(active, &cell))
                {
                    state.summary.inflight = None;
                }
                if watch_live && watch_live_after && state.epoch == epoch_before {
                    if let Ok(ref val) = result {
                        state.summary.cached = Some((epoch_before, Arc::clone(val)));
                    }
                }
            }
        }

        result
    }

    pub(in crate::routes) async fn get_or_compute_progress<F, Fut>(
        &self,
        owner: i64,
        key: ProgressCacheKey,
        compute: F,
    ) -> Result<Arc<Value>, projects::ProjectRouteError>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<Value, projects::ProjectRouteError>>,
    {
        let (watch_live, epoch_before) = self.watch_live_and_epoch(owner);
        if watch_live {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(state) = guard.owners.get(&owner) {
                if let Some(entry) = state.progress.get(&key) {
                    if let Some((cached_epoch, ref val)) = entry.cached {
                        if cached_epoch == epoch_before {
                            return Ok(Arc::clone(val));
                        }
                    }
                }
            }
        }

        let value = Arc::new(compute().await?);

        let watch_live_after = self
            .watch
            .get()
            .and_then(Weak::upgrade)
            .is_some_and(|sse| sse.is_watch_connected());
        if watch_live && watch_live_after {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(state) = guard.owners.get_mut(&owner) {
                if state.epoch == epoch_before {
                    state.progress.entry(key).or_default().cached =
                        Some((epoch_before, Arc::clone(&value)));
                }
            }
        }

        Ok(value)
    }

    pub(in crate::routes) async fn get_or_compute_attention_extra<T, F, Fut>(
        &self,
        owner: i64,
        compute: F,
    ) -> Result<Arc<T>, RouteStorageError>
    where
        T: Send + Sync + 'static,
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T, RouteStorageError>>,
    {
        let (watch_live, epoch_before) = self.watch_live_and_epoch(owner);
        let (cell, is_leader) = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let global = guard.global_epoch;
            let state = guard
                .owners
                .entry(owner)
                .or_insert_with(|| OwnerState::new(global));
            if watch_live {
                if let Some((cached_epoch, ref any_val)) = state.attention_extra.cached {
                    if cached_epoch == epoch_before {
                        if let Ok(typed) = Arc::clone(any_val).downcast::<T>() {
                            return Ok(typed);
                        }
                    }
                }
            }
            if let Some((flight_epoch, ref existing)) = state.attention_extra.inflight {
                if flight_epoch == epoch_before {
                    (Arc::clone(existing), false)
                } else {
                    let created = Arc::new(OnceCell::new());
                    state.attention_extra.inflight = Some((epoch_before, Arc::clone(&created)));
                    (created, true)
                }
            } else {
                let created = Arc::new(OnceCell::new());
                state.attention_extra.inflight = Some((epoch_before, Arc::clone(&created)));
                (created, true)
            }
        };

        let erased = cell
            .get_or_init(|| async {
                compute()
                    .await
                    .map(|val| Arc::new(val) as Arc<dyn std::any::Any + Send + Sync>)
            })
            .await
            .clone();

        if is_leader {
            let watch_live_after = self
                .watch
                .get()
                .and_then(Weak::upgrade)
                .is_some_and(|sse| sse.is_watch_connected());
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(state) = guard.owners.get_mut(&owner) {
                if state
                    .attention_extra
                    .inflight
                    .as_ref()
                    .is_some_and(|(_, active)| Arc::ptr_eq(active, &cell))
                {
                    state.attention_extra.inflight = None;
                }
                if watch_live && watch_live_after && state.epoch == epoch_before {
                    if let Ok(ref val) = erased {
                        state.attention_extra.cached = Some((epoch_before, Arc::clone(val)));
                    }
                }
            }
        }

        let any_arc = erased?;
        any_arc.downcast::<T>().map_err(|_| {
            RouteStorageError::new(
                "internal_error",
                "Attention cache type mismatch",
                false,
                None,
                None,
            )
        })
    }
}

async fn load_shared_snapshot(
    routes: &NativeRoutes,
    owner: i64,
) -> Result<SharedOwnerCoordinationSnapshot, RouteStorageError> {
    let watchdog = router::watchdog_location(routes, owner);
    let q_prefix = format!("{owner}:");
    let owner_prefix = format!("{owner}:");
    let mut busy_q = Map::new();
    busy_q.insert("user_id".to_owned(), Value::from(owner));
    busy_q.insert(
        "task_kinds".to_owned(),
        json!([
            "conversation-attempt",
            tofu_contracts::conversation_dispatch::PLANNER_JOB_KIND
        ]),
    );

    let bindings_fut = async {
        let mut all_rows: Vec<Value> = Vec::new();
        let mut after_key = String::new();
        loop {
            let rows = router::coordination_binding_page_with_limit(
                routes,
                owner,
                &after_key,
                router::RECORD_LIST_PROTOCOL_MAX_PAGE,
            )
            .await?;
            let count = rows.len();
            let last_key = rows
                .last()
                .and_then(|row| row.get("key"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            all_rows.extend(rows);
            if count < router::RECORD_LIST_PROTOCOL_MAX_PAGE
                || last_key.is_empty()
                || last_key == after_key
            {
                break;
            }
            after_key = last_key;
        }
        let mut watchdog_conv_id = String::new();
        let mut row_items: Vec<(String, &Value)> = Vec::with_capacity(all_rows.len());
        let mut row_is_watchdog: Vec<bool> = Vec::with_capacity(all_rows.len());
        for row in &all_rows {
            let Some(raw_proj) = row
                .get("value")
                .and_then(|v| v.get("projectPath"))
                .and_then(Value::as_str)
            else {
                continue;
            };
            let norm = normalize_project_path(raw_proj);
            if norm.is_empty() {
                continue;
            }
            let is_wd = norm == watchdog;
            if is_wd {
                if let Some(cid) = row
                    .get("value")
                    .and_then(|v| v.get("conversationId"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    watchdog_conv_id = cid.to_owned();
                }
            }
            row_items.push((norm, row));
            row_is_watchdog.push(is_wd);
        }
        let resolved =
            router::resolve_coordination_binding_rows_batch(routes, owner, row_items).await;
        let mut available_bindings = Vec::new();
        let mut unavailable_bindings = Vec::new();
        let mut had_non_watchdog_binding_err = false;
        for (res, is_wd) in resolved.into_iter().zip(row_is_watchdog) {
            match res {
                Ok(binding) => {
                    if binding.availability == "available" && !binding.conversation_id.is_empty() {
                        available_bindings.push(binding);
                    } else {
                        unavailable_bindings.push(binding);
                    }
                }
                Err(_) => {
                    if !is_wd {
                        had_non_watchdog_binding_err = true;
                    }
                }
            }
        }
        let (heads, reports) = tokio::join!(
            projects::read_progress_heads_batch(routes, owner, &available_bindings),
            projects::coordinator_report_metadata_batch(routes, owner, &available_bindings),
        );
        let progress_heads = heads.into_iter().map(|r| r.map_err(|_| ())).collect();
        let report_views = reports.into_iter().map(|r| r.map_err(|_| ())).collect();
        Ok::<_, RouteStorageError>((
            available_bindings,
            unavailable_bindings,
            had_non_watchdog_binding_err,
            watchdog_conv_id,
            progress_heads,
            report_views,
        ))
    };

    let (bindings_res, worker_rows, questions, busy_jobs, watchdog_live_sigs, watchdog_open_sigs) = tokio::join!(
        bindings_fut,
        router::list_namespace_records(routes, owner, router::WORKER_ASSIGNMENT_NAMESPACE, ""),
        router::list_namespace_records(routes, owner, router::QUESTIONS_NAMESPACE, &q_prefix),
        routes.query("worker_job.active.list", busy_q),
        router::list_namespace_records(routes, owner, router::WATCHDOG_SIGNALS_NAMESPACE, "sig:"),
        router::list_namespace_records(
            routes,
            owner,
            router::WATCHDOG_OPEN_SIGNALS_NAMESPACE,
            &owner_prefix,
        ),
    );

    let (
        available_bindings,
        unavailable_bindings,
        had_non_watchdog_binding_err,
        watchdog_conv_id,
        progress_heads,
        report_views,
    ) = bindings_res?;

    Ok(SharedOwnerCoordinationSnapshot {
        available_bindings,
        unavailable_bindings,
        had_non_watchdog_binding_err,
        watchdog_conv_id,
        progress_heads,
        report_views,
        worker_rows,
        questions,
        busy_jobs,
        watchdog_live_sigs,
        watchdog_open_sigs,
        dispatch_assignments: OnceCell::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Notify;

    #[tokio::test]
    async fn single_flight_coalesces_concurrent_summary_reads_for_same_owner() {
        let cache = Arc::new(OwnerCoordinationCache::default());
        let calls = Arc::new(AtomicUsize::new(0));
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());

        let c1 = Arc::clone(&cache);
        let calls1 = Arc::clone(&calls);
        let started1 = Arc::clone(&started);
        let release1 = Arc::clone(&release);
        let t1 = tokio::spawn(async move {
            c1.get_or_compute_summary(42, || async move {
                calls1.fetch_add(1, Ordering::SeqCst);
                started1.notify_one();
                release1.notified().await;
                Ok(json!({ "ok": true, "owner": 42 }))
            })
            .await
        });

        started.notified().await;

        let c2 = Arc::clone(&cache);
        let calls2 = Arc::clone(&calls);
        let t2 = tokio::spawn(async move {
            c2.get_or_compute_summary(42, || async move {
                calls2.fetch_add(1, Ordering::SeqCst);
                Ok(json!({ "ok": false }))
            })
            .await
        });

        tokio::task::yield_now().await;
        release.notify_waiters();

        let r1 = t1.await.expect("task 1").expect("summary 1");
        let r2 = t2.await.expect("task 2").expect("summary 2");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(Arc::ptr_eq(&r1, &r2));
        assert_eq!(*r1, json!({ "ok": true, "owner": 42 }));

        // Without a live commit watch, completed snapshots are not retained
        // across sequential requests (fail-closed against stale reads).
        let r3 = cache
            .get_or_compute_summary(42, || async {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(json!({ "ok": true, "fresh": true }))
            })
            .await
            .expect("summary 3");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(*r3, json!({ "ok": true, "fresh": true }));
    }

    #[test]
    fn invalidate_advances_only_targeted_owner_epoch() {
        let cache = OwnerCoordinationCache::default();
        let e1_before = cache.current_epoch(1);
        let e2_before = cache.current_epoch(2);

        cache.invalidate(Some(1));
        assert!(cache.current_epoch(1) > e1_before);
        assert_eq!(cache.current_epoch(2), e2_before);

        let e1_mid = cache.current_epoch(1);
        cache.invalidate_for_scopes(Some(&[(2, "conversation:abc".to_owned())]));
        assert_eq!(cache.current_epoch(1), e1_mid);
        assert!(cache.current_epoch(2) > e2_before);

        let e1_prev = cache.current_epoch(1);
        let e2_prev = cache.current_epoch(2);
        cache.invalidate(None);
        assert!(cache.current_epoch(1) > e1_prev);
        assert!(cache.current_epoch(2) > e2_prev);
    }
}
