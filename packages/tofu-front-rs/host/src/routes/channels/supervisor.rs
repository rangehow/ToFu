//! Unified multi-owner Rust channel supervisor and canonical outbox drainer.
//!
//! Discovers enabled channel accounts across ALL owners in `channels.v1`
//! using the contract-driven channel registry (`wechat`, `wecom`, `qq`,
//! `feishu`, `telegram`, `webhook`, `github` — never hardcoding owner 1),
//! manages live native sessions, drains pending GitHub inbound events, and
//! continuously drains `u{owner}/outbox-active/{channel}:*` in per-thread
//! `queueSeq` order with semantic chunking, P4 `unknown` reconciliation, and
//! truthful error/deferral/auth-expiry handling.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Map, Value};
use tokio::sync::{oneshot, Mutex, Notify};
use tokio::task::{JoinHandle, JoinSet};

use tofu_channels_router::channels::{model, outbox, platforms, registry, runtime};

use crate::routes::{now_millis, now_seconds, NativeRoutes, RouteStorageError};

use super::inbound_delivery::{
    account_binding, drain_pending_github_events, remove_outbox_active_index,
    set_account_status_if_matches, update_thread_bot_reply, SendOutcome,
};
use super::{
    feishu_bridge, protocol_bridge, qq_bridge, store_get_with, store_put_with,
    store_scan_keys_with, store_scan_with, telegram_bridge, webhook_bridge, wechat_bridge,
    wecom_bridge,
};

/// Existing channel supervision cadence (matches docs/CHANNELS.md C6/C12).
const RECONCILE_TICK: Duration = Duration::from_secs(30);
/// Lightweight outbox / pending-event check cadence for cross-process writes
/// (e.g. `tofu-engine` writing `channels.v1` outbox items or `GitHubInbox`
/// writing pending events) while at least one channel account is enabled.
const OUTBOX_WATCH_TICK: Duration = Duration::from_secs(1);

/// Optional endpoint & protocol-adapter overrides used by deterministic
/// loopback integration tests and out-of-process `channel_protocol_v1` adapters.
#[derive(Clone, Debug, Default)]
pub struct SupervisorOverrides {
    pub wechat_api_base: Option<String>,
    pub wecom_ws_url: Option<String>,
    pub wecom_heartbeat: Option<Duration>,
    pub qq_endpoints: Option<qq_bridge::QQEndpoints>,
    pub qq_heartbeat: Option<Duration>,
    pub feishu_endpoints: Option<feishu_bridge::FeishuEndpoints>,
    pub telegram_endpoints: Option<telegram_bridge::TelegramEndpoints>,
    pub webhook_target_url: Option<String>,
    pub protocol_handles: HashMap<(i64, String), protocol_bridge::ProtocolAdapterHandle>,
}

struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[derive(Clone, Copy)]
struct StopSignal<'a> {
    stopped: &'a AtomicBool,
    notify: &'a Notify,
}

impl StopSignal<'_> {
    fn is_stopped(self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    async fn wait(self) {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.is_stopped() {
                return;
            }
            notified.await;
        }
    }
}

async fn run_unless_stopped<T>(
    stop: Option<StopSignal<'_>>,
    future: impl std::future::Future<Output = T>,
) -> Option<T> {
    match stop {
        Some(signal) => {
            if signal.is_stopped() {
                return None;
            }
            tokio::select! {
                biased;
                _ = signal.wait() => None,
                value = future => Some(value),
            }
        }
        None => Some(future.await),
    }
}

/// Handle to the running channel supervisor, supporting graceful shutdown.
pub struct ChannelSupervisorHandle {
    stopped: Arc<AtomicBool>,
    stop_notify: Arc<Notify>,
    task: Mutex<Option<JoinHandle<()>>>,
}

impl ChannelSupervisorHandle {
    /// Signal graceful stop without waiting for hosted channel tasks to exit.
    pub fn begin_stop(&self) {
        self.stopped.store(true, Ordering::Release);
        self.stop_notify.notify_waiters();
    }

    /// Request graceful stop of the supervisor and every hosted channel
    /// session, then wait for all tasks to exit. Aborts the supervisor task if
    /// the caller cancels or times out this future.
    pub async fn stop(&self) {
        self.begin_stop();
        let handle = self.task.lock().await.take();
        if let Some(handle) = handle {
            let mut guard = AbortOnDrop(handle);
            let _ = (&mut guard.0).await;
        }
    }
}

/// Start the unified multi-owner channel supervisor on the current Tokio runtime.
pub fn start(routes: Arc<NativeRoutes>) -> ChannelSupervisorHandle {
    start_with_overrides(routes, SupervisorOverrides::default())
}

/// Start the unified channel supervisor with injectable test overrides.
pub fn start_with_overrides(
    routes: Arc<NativeRoutes>,
    overrides: SupervisorOverrides,
) -> ChannelSupervisorHandle {
    let stopped = Arc::new(AtomicBool::new(false));
    let stop_notify = Arc::new(Notify::new());
    let task_stopped = Arc::clone(&stopped);
    let task_stop_notify = Arc::clone(&stop_notify);
    let task = crate::spawn_task(async move {
        run_supervisor(routes, overrides, task_stopped, task_stop_notify).await;
    });
    ChannelSupervisorHandle {
        stopped,
        stop_notify,
        task: Mutex::new(Some(task)),
    }
}

struct ActiveSession {
    binding: Value,
    stop_tx: Option<oneshot::Sender<()>>,
    stop_flag: Arc<AtomicBool>,
    task: JoinHandle<()>,
    wecom_handle: Option<wecom_bridge::WeComHandle>,
    qq_tokens: Option<qq_bridge::QQTokenCache>,
    feishu_tokens: Option<feishu_bridge::FeishuTokenCache>,
}

impl ActiveSession {
    fn signal_stop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
    }

    async fn stop_and_join(mut self) {
        self.signal_stop();
        let mut task = AbortOnDrop(self.task);
        let _ = tokio::time::timeout(Duration::from_secs(3), &mut task.0).await;
        if !task.0.is_finished() {
            task.0.abort();
            let _ = (&mut task.0).await;
        }
    }
}

/// Ensures every hosted session task is signaled and aborted if `run_supervisor`
/// itself is cancelled past the outer server shutdown deadline.
struct OwnedSessions(HashMap<(i64, String), ActiveSession>);

impl Drop for OwnedSessions {
    fn drop(&mut self) {
        for session in self.0.values_mut() {
            session.signal_stop();
            session.task.abort();
        }
    }
}

#[derive(Clone, Debug)]
struct DiscoveredAccount {
    owner: i64,
    channel: String,
    record: Map<String, Value>,
}

/// Parse a `channels.v1` key matching `u{owner}/account/{channel}` against
/// the contract-driven channel registry (ignoring retired channels like `dx`).
pub(crate) fn parse_account_key(key: &str) -> Option<(i64, String)> {
    let rest = key.strip_prefix('u')?;
    let (owner_str, channel) = rest.split_once("/account/")?;
    if owner_str.is_empty() || !owner_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let owner = owner_str.parse::<i64>().ok().filter(|&n| n > 0)?;
    if registry::lookup(channel).is_some_and(|spec| !spec.retired) {
        Some((owner, channel.to_owned()))
    } else {
        None
    }
}

async fn discover_accounts(
    routes: &NativeRoutes,
    previous: &[DiscoveredAccount],
) -> Result<Vec<DiscoveredAccount>, RouteStorageError> {
    // List keys with `include_value: false` first so channel events, threads,
    // outbox records, and audit entries are never deserialized during account
    // discovery; fetch full values ONLY for matching `u{owner}/account/{ch}` keys.
    let keys = store_scan_keys_with(&routes.store, "u").await?;
    let mut out = Vec::new();
    for key in keys {
        let Some((owner, channel)) = parse_account_key(&key) else {
            continue;
        };
        match store_get_with(&routes.store, &key).await {
            Ok((Some(record), _)) => out.push(DiscoveredAccount {
                owner,
                channel,
                record,
            }),
            Ok((None, _)) => {}
            Err(err) => {
                // Isolate single-account read errors so one unreadable key never
                // drops healthy accounts or terminates its still-live session.
                let retained = previous
                    .iter()
                    .find(|acc| acc.owner == owner && acc.channel == channel)
                    .cloned();
                eprintln!(
                    "[ChannelSupervisor] account_read_failed owner={owner} channel={channel} key={key} code={} retryable={} detail={} retained_cached={}",
                    err.code,
                    err.retryable,
                    err.message,
                    retained.is_some()
                );
                if let Some(prev) = retained {
                    out.push(prev);
                }
            }
        }
    }
    Ok(out)
}

async fn refresh_all_accounts(
    routes: &NativeRoutes,
    current_accounts: &mut Vec<DiscoveredAccount>,
) -> bool {
    match discover_accounts(routes, current_accounts).await {
        Ok(accounts) => {
            *current_accounts = accounts;
            true
        }
        Err(err) => {
            eprintln!(
                "[ChannelSupervisor] discover_accounts_failed code={} retryable={} detail={} retained_cached={}",
                err.code,
                err.retryable,
                err.message,
                current_accounts.len()
            );
            false
        }
    }
}

fn remove_accounts(accounts: &mut Vec<DiscoveredAccount>, keys: &[(i64, String)]) {
    if keys.is_empty() {
        return;
    }
    accounts.retain(|acc| {
        !keys
            .iter()
            .any(|(owner, channel)| *owner == acc.owner && channel == &acc.channel)
    });
}

/// Reload durable records for sessions that just exited so a bridge that wrote
/// `needs_login` / `kicked` / `logged_out` or was disabled/deleted is never
/// respawned from a stale `current_accounts` snapshot.
///
/// Fails closed on read error: an unreadable reaped account is removed from
/// `current_accounts` so it will neither respawn nor drain until a later
/// reconcile succeeds, while every other account stays intact.
async fn refresh_reaped_accounts(
    routes: &NativeRoutes,
    reaped: &[(i64, String)],
    current_accounts: &mut Vec<DiscoveredAccount>,
) {
    for (owner, channel) in reaped {
        let key = format!("u{owner}/account/{channel}");
        match store_get_with(&routes.store, &key).await {
            Ok((Some(record), _)) => {
                if let Some(existing) = current_accounts
                    .iter_mut()
                    .find(|acc| acc.owner == *owner && acc.channel == *channel)
                {
                    existing.record = record;
                } else {
                    current_accounts.push(DiscoveredAccount {
                        owner: *owner,
                        channel: channel.clone(),
                        record,
                    });
                }
            }
            Ok((None, _)) => {
                current_accounts.retain(|acc| !(acc.owner == *owner && acc.channel == *channel));
            }
            Err(err) => {
                eprintln!(
                    "[ChannelSupervisor] reaped_account_refresh_failed owner={owner} channel={channel} key={key} code={} retryable={} detail={} (withholding respawn until next reconcile)",
                    err.code, err.retryable, err.message
                );
                current_accounts.retain(|acc| !(acc.owner == *owner && acc.channel == *channel));
            }
        }
    }
}

fn account_is_terminal_stopped(account: &Map<String, Value>) -> bool {
    let state = account
        .get("status")
        .and_then(|s| s.get("state"))
        .and_then(Value::as_str)
        .unwrap_or("");
    matches!(state, "needs_login" | "kicked" | "logged_out")
}

fn has_enabled_accounts(
    sessions: &HashMap<(i64, String), ActiveSession>,
    accounts: &[DiscoveredAccount],
) -> bool {
    !sessions.is_empty()
        || accounts.iter().any(|a| {
            a.record
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        })
}

async fn run_supervisor(
    routes: Arc<NativeRoutes>,
    overrides: SupervisorOverrides,
    stopped: Arc<AtomicBool>,
    stop_notify: Arc<Notify>,
) {
    let stop = StopSignal {
        stopped: &stopped,
        notify: &stop_notify,
    };
    let config_wake = routes.channel_supervisor_wake();
    let outbox_wake = routes.channel_outbox_wake();
    let mut sessions = OwnedSessions(HashMap::new());
    let mut qq_token_caches: HashMap<i64, qq_bridge::QQTokenCache> = HashMap::new();
    let mut feishu_token_caches: HashMap<i64, feishu_bridge::FeishuTokenCache> = HashMap::new();

    let mut reconcile_interval = tokio::time::interval(RECONCILE_TICK);
    reconcile_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut outbox_interval = tokio::time::interval(OUTBOX_WATCH_TICK);
    outbox_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    // Immediate startup pass (cancel read-only discovery immediately on stop).
    let mut current_accounts = Vec::new();
    let mut next_retry_at_ms = None;
    // Storage readiness gate: during a native storage start/restart the
    // authority is not yet serving. Waiting here (cancellable by stop) avoids
    // burning discovery passes and logging `discover_accounts_failed` for a
    // boot that is still opening its authority.
    if run_unless_stopped(Some(stop), routes.wait_for_storage_ready())
        .await
        .is_none()
    {
        return;
    }
    if let Some(refreshed) = run_unless_stopped(
        Some(stop),
        refresh_all_accounts(&routes, &mut current_accounts),
    )
    .await
    {
        if refreshed && !stop.is_stopped() {
            reconcile_sessions_with_stop(
                &routes,
                &overrides,
                &mut current_accounts,
                &mut sessions.0,
                &mut qq_token_caches,
                &mut feishu_token_caches,
                Some(stop),
            )
            .await;
        }
        if !stop.is_stopped() {
            next_retry_at_ms = drain_all_owners_with_stop(
                &routes,
                &overrides,
                &mut current_accounts,
                &mut sessions.0,
                &mut qq_token_caches,
                &mut feishu_token_caches,
                Some(stop),
            )
            .await;
        }
    }

    loop {
        if stop.is_stopped() {
            break;
        }
        let has_enabled = has_enabled_accounts(&sessions.0, &current_accounts);

        enum Trigger {
            Stop,
            Reconcile,
            Outbox,
        }

        let trigger = tokio::select! {
            biased;
            _ = stop.wait() => Trigger::Stop,
            _ = config_wake.notified() => Trigger::Reconcile,
            _ = outbox_wake.notified() => Trigger::Outbox,
            _ = wait_until(next_retry_at_ms) => Trigger::Outbox,
            _ = reconcile_interval.tick() => Trigger::Reconcile,
            _ = outbox_interval.tick(), if has_enabled => Trigger::Outbox,
        };

        if stop.is_stopped() || matches!(trigger, Trigger::Stop) {
            break;
        }

        match trigger {
            Trigger::Reconcile => {
                next_retry_at_ms = run_reconcile_pass_with_stop(
                    &routes,
                    &overrides,
                    &mut current_accounts,
                    &mut sessions.0,
                    &mut qq_token_caches,
                    &mut feishu_token_caches,
                    Some(stop),
                )
                .await;
            }
            Trigger::Outbox => {
                next_retry_at_ms = run_outbox_pass_with_stop(
                    &routes,
                    &overrides,
                    has_enabled,
                    &mut current_accounts,
                    &mut sessions.0,
                    &mut qq_token_caches,
                    &mut feishu_token_caches,
                    Some(stop),
                )
                .await;
            }
            Trigger::Stop => break,
        }
    }

    // Graceful shutdown: stop and join all active channel sessions concurrently.
    stop_sessions(sessions.0.drain().map(|(_, session)| session)).await;
}

async fn stop_sessions(sessions: impl IntoIterator<Item = ActiveSession>) {
    let mut join_set = JoinSet::new();
    for mut session in sessions {
        session.signal_stop();
        join_set.spawn(session.stop_and_join());
    }
    while join_set.join_next().await.is_some() {}
}

#[cfg(test)]
async fn run_reconcile_pass(
    routes: &Arc<NativeRoutes>,
    overrides: &SupervisorOverrides,
    current_accounts: &mut Vec<DiscoveredAccount>,
    sessions: &mut HashMap<(i64, String), ActiveSession>,
    qq_token_caches: &mut HashMap<i64, qq_bridge::QQTokenCache>,
    feishu_token_caches: &mut HashMap<i64, feishu_bridge::FeishuTokenCache>,
) -> Option<i64> {
    run_reconcile_pass_with_stop(
        routes,
        overrides,
        current_accounts,
        sessions,
        qq_token_caches,
        feishu_token_caches,
        None,
    )
    .await
}

async fn run_reconcile_pass_with_stop(
    routes: &Arc<NativeRoutes>,
    overrides: &SupervisorOverrides,
    current_accounts: &mut Vec<DiscoveredAccount>,
    sessions: &mut HashMap<(i64, String), ActiveSession>,
    qq_token_caches: &mut HashMap<i64, qq_bridge::QQTokenCache>,
    feishu_token_caches: &mut HashMap<i64, feishu_bridge::FeishuTokenCache>,
    stop: Option<StopSignal<'_>>,
) -> Option<i64> {
    let reaped = reap_finished_sessions(sessions).await;
    if stop.is_some_and(StopSignal::is_stopped) {
        return None;
    }
    // Drop reaped accounts before discovery so a per-key read error on an
    // exited session fails closed (no respawn from stale cache) while still-live
    // sessions retain their last-known snapshot on transient read failures.
    remove_accounts(current_accounts, &reaped);
    let refreshed =
        run_unless_stopped(stop, refresh_all_accounts(routes, current_accounts)).await?;
    if refreshed && !stop.is_some_and(StopSignal::is_stopped) {
        reconcile_sessions_with_stop(
            routes,
            overrides,
            current_accounts,
            sessions,
            qq_token_caches,
            feishu_token_caches,
            stop,
        )
        .await;
    }
    if stop.is_some_and(StopSignal::is_stopped) {
        return None;
    }
    if !current_accounts.is_empty() {
        let mut by_owner: HashMap<i64, Vec<(String, Value)>> = HashMap::new();
        for acc in current_accounts.iter() {
            by_owner
                .entry(acc.owner)
                .or_default()
                .push((acc.channel.clone(), Value::Object(acc.record.clone())));
        }
        let _ = run_unless_stopped(
            stop,
            super::owner_progress::evaluate_all_owners_progress(routes, &by_owner),
        )
        .await;
    }
    if stop.is_some_and(StopSignal::is_stopped) {
        return None;
    }
    drain_all_owners_with_stop(
        routes,
        overrides,
        current_accounts,
        sessions,
        qq_token_caches,
        feishu_token_caches,
        stop,
    )
    .await
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
async fn run_outbox_pass(
    routes: &Arc<NativeRoutes>,
    overrides: &SupervisorOverrides,
    has_enabled: bool,
    current_accounts: &mut Vec<DiscoveredAccount>,
    sessions: &mut HashMap<(i64, String), ActiveSession>,
    qq_token_caches: &mut HashMap<i64, qq_bridge::QQTokenCache>,
    feishu_token_caches: &mut HashMap<i64, feishu_bridge::FeishuTokenCache>,
) -> Option<i64> {
    run_outbox_pass_with_stop(
        routes,
        overrides,
        has_enabled,
        current_accounts,
        sessions,
        qq_token_caches,
        feishu_token_caches,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_outbox_pass_with_stop(
    routes: &Arc<NativeRoutes>,
    overrides: &SupervisorOverrides,
    has_enabled: bool,
    current_accounts: &mut Vec<DiscoveredAccount>,
    sessions: &mut HashMap<(i64, String), ActiveSession>,
    qq_token_caches: &mut HashMap<i64, qq_bridge::QQTokenCache>,
    feishu_token_caches: &mut HashMap<i64, feishu_bridge::FeishuTokenCache>,
    stop: Option<StopSignal<'_>>,
) -> Option<i64> {
    // Reuse live `current_accounts` on periodic outbox ticks when an account is
    // already known to be enabled; if an outbox wake arrives while `has_enabled`
    // is still false (e.g., an account was enabled after startup and outbox woke
    // before reconcile ran), refresh `current_accounts` immediately so delivery
    // is never delayed. When any session exited (`!reaped.is_empty()`), reload
    // the reaped accounts (failing closed on error) before reconciling so
    // `needs_login` / `kicked` / `logged_out` bridges are never respawned.
    let reaped = reap_finished_sessions(sessions).await;
    if stop.is_some_and(StopSignal::is_stopped) {
        return None;
    }
    if !has_enabled {
        remove_accounts(current_accounts, &reaped);
        let refreshed =
            run_unless_stopped(stop, refresh_all_accounts(routes, current_accounts)).await?;
        if refreshed && !stop.is_some_and(StopSignal::is_stopped) {
            reconcile_sessions_with_stop(
                routes,
                overrides,
                current_accounts,
                sessions,
                qq_token_caches,
                feishu_token_caches,
                stop,
            )
            .await;
        }
    } else if !reaped.is_empty() {
        run_unless_stopped(
            stop,
            refresh_reaped_accounts(routes, &reaped, current_accounts),
        )
        .await?;
        reconcile_sessions_with_stop(
            routes,
            overrides,
            current_accounts,
            sessions,
            qq_token_caches,
            feishu_token_caches,
            stop,
        )
        .await;
    }
    if stop.is_some_and(StopSignal::is_stopped) {
        return None;
    }
    drain_all_owners_with_stop(
        routes,
        overrides,
        current_accounts,
        sessions,
        qq_token_caches,
        feishu_token_caches,
        stop,
    )
    .await
}

async fn wait_until(target_ms: Option<i64>) {
    match target_ms {
        Some(at_ms) => {
            let delta = at_ms.saturating_sub(now_millis()).max(0) as u64;
            tokio::time::sleep(Duration::from_millis(delta)).await;
        }
        None => std::future::pending::<()>().await,
    }
}

async fn reap_finished_sessions(
    sessions: &mut HashMap<(i64, String), ActiveSession>,
) -> Vec<(i64, String)> {
    let finished_keys: Vec<(i64, String)> = sessions
        .iter()
        .filter(|&(_k, s)| s.task.is_finished())
        .map(|(k, _s)| k.clone())
        .collect();
    let mut reaped = Vec::with_capacity(finished_keys.len());
    for key in finished_keys {
        if let Some(session) = sessions.remove(&key) {
            let _ = session.task.await;
            reaped.push(key);
        }
    }
    reaped
}

#[cfg(test)]
async fn reconcile_sessions(
    routes: &Arc<NativeRoutes>,
    overrides: &SupervisorOverrides,
    accounts: &mut Vec<DiscoveredAccount>,
    sessions: &mut HashMap<(i64, String), ActiveSession>,
    qq_token_caches: &mut HashMap<i64, qq_bridge::QQTokenCache>,
    feishu_token_caches: &mut HashMap<i64, feishu_bridge::FeishuTokenCache>,
) {
    reconcile_sessions_with_stop(
        routes,
        overrides,
        accounts,
        sessions,
        qq_token_caches,
        feishu_token_caches,
        None,
    )
    .await;
}

async fn reconcile_sessions_with_stop(
    routes: &Arc<NativeRoutes>,
    overrides: &SupervisorOverrides,
    accounts: &mut Vec<DiscoveredAccount>,
    sessions: &mut HashMap<(i64, String), ActiveSession>,
    qq_token_caches: &mut HashMap<i64, qq_bridge::QQTokenCache>,
    feishu_token_caches: &mut HashMap<i64, feishu_bridge::FeishuTokenCache>,
    stop: Option<StopSignal<'_>>,
) {
    let reaped = reap_finished_sessions(sessions).await;
    if !reaped.is_empty()
        && run_unless_stopped(stop, refresh_reaped_accounts(routes, &reaped, accounts))
            .await
            .is_none()
    {
        return;
    }
    if stop.is_some_and(StopSignal::is_stopped) {
        return;
    }

    let mut desired: BTreeMap<(i64, String), &Map<String, Value>> = BTreeMap::new();
    for acc in accounts.iter() {
        // Out-of-process protocol_handles are externally managed.
        if overrides
            .protocol_handles
            .contains_key(&(acc.owner, acc.channel.clone()))
        {
            continue;
        }
        let ready = match acc.channel.as_str() {
            "wechat" => wechat_bridge::account_ready_for_session(&acc.record),
            "wecom" => wecom_bridge::account_ready_for_session(&acc.record),
            "qq" => qq_bridge::account_ready_for_session(&acc.record),
            "feishu" => feishu_bridge::account_ready_for_session(&acc.record),
            "telegram" => telegram_bridge::account_ready_for_session(&acc.record),
            _ => false,
        };
        if ready && !account_is_terminal_stopped(&acc.record) {
            desired.insert((acc.owner, acc.channel.clone()), &acc.record);
        }
    }

    // Stop any session that is no longer desired or whose binding changed.
    let to_stop: Vec<(i64, String)> = sessions
        .iter()
        .filter_map(|(key, session)| match desired.get(key) {
            None => Some(key.clone()),
            Some(rec) if account_binding(rec) != session.binding => Some(key.clone()),
            Some(_) => None,
        })
        .collect();
    stop_sessions(to_stop.into_iter().filter_map(|key| sessions.remove(&key))).await;

    if stop.is_some_and(StopSignal::is_stopped) {
        return;
    }

    // Start sessions for every desired (owner, channel) without a live task.
    for ((owner, channel), rec) in desired {
        let key = (owner, channel.clone());
        if sessions.contains_key(&key) {
            continue;
        }
        let binding = account_binding(rec);
        let (stop_tx, stop_rx) = oneshot::channel();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let task_routes = Arc::clone(routes);
        let task_flag = Arc::clone(&stop_flag);

        let session = match channel.as_str() {
            "wechat" => {
                let api_override = overrides.wechat_api_base.clone();
                let task = crate::spawn_task(async move {
                    wechat_bridge::run_session(
                        task_routes,
                        owner,
                        stop_rx,
                        task_flag,
                        api_override,
                    )
                    .await;
                });
                ActiveSession {
                    binding,
                    stop_tx: Some(stop_tx),
                    stop_flag,
                    task,
                    wecom_handle: None,
                    qq_tokens: None,
                    feishu_tokens: None,
                }
            }
            "wecom" => {
                let (handle, outbound_rx) = wecom_bridge::create_handle_channel();
                let task_handle = handle.clone();
                let ws_override = overrides.wecom_ws_url.clone();
                let hb_override = overrides.wecom_heartbeat;
                let task = crate::spawn_task(async move {
                    wecom_bridge::run_session(
                        task_routes,
                        owner,
                        task_handle,
                        outbound_rx,
                        stop_rx,
                        task_flag,
                        ws_override,
                        hb_override,
                    )
                    .await;
                });
                ActiveSession {
                    binding,
                    stop_tx: Some(stop_tx),
                    stop_flag,
                    task,
                    wecom_handle: Some(handle),
                    qq_tokens: None,
                    feishu_tokens: None,
                }
            }
            "qq" => {
                let token_cache = qq_token_caches.entry(owner).or_default().clone();
                let task_cache = token_cache.clone();
                let ep_override = overrides.qq_endpoints.clone();
                let hb_override = overrides.qq_heartbeat;
                let task = crate::spawn_task(async move {
                    qq_bridge::run_session(
                        task_routes,
                        owner,
                        task_cache,
                        stop_rx,
                        task_flag,
                        ep_override,
                        hb_override,
                    )
                    .await;
                });
                ActiveSession {
                    binding,
                    stop_tx: Some(stop_tx),
                    stop_flag,
                    task,
                    wecom_handle: None,
                    qq_tokens: Some(token_cache),
                    feishu_tokens: None,
                }
            }
            "feishu" => {
                let token_cache = feishu_token_caches.entry(owner).or_default().clone();
                let task_cache = token_cache.clone();
                let ep_override = overrides
                    .feishu_endpoints
                    .clone()
                    .or_else(|| routes.feishu_endpoints_override());
                let task = crate::spawn_task(async move {
                    feishu_bridge::run_session(
                        task_routes,
                        owner,
                        task_cache,
                        stop_rx,
                        task_flag,
                        ep_override,
                    )
                    .await;
                });
                ActiveSession {
                    binding,
                    stop_tx: Some(stop_tx),
                    stop_flag,
                    task,
                    wecom_handle: None,
                    qq_tokens: None,
                    feishu_tokens: Some(token_cache),
                }
            }
            "telegram" => {
                let ep_override = overrides
                    .telegram_endpoints
                    .clone()
                    .or_else(|| routes.telegram_endpoints_override());
                let task = crate::spawn_task(async move {
                    telegram_bridge::run_session(
                        task_routes,
                        owner,
                        stop_rx,
                        task_flag,
                        ep_override,
                    )
                    .await;
                });
                ActiveSession {
                    binding,
                    stop_tx: Some(stop_tx),
                    stop_flag,
                    task,
                    wecom_handle: None,
                    qq_tokens: None,
                    feishu_tokens: None,
                }
            }
            _ => continue,
        };
        sessions.insert(key, session);
    }
}

#[cfg(test)]
async fn drain_all_owners(
    routes: &Arc<NativeRoutes>,
    overrides: &SupervisorOverrides,
    accounts: &mut [DiscoveredAccount],
    sessions: &mut HashMap<(i64, String), ActiveSession>,
    qq_token_caches: &mut HashMap<i64, qq_bridge::QQTokenCache>,
    feishu_token_caches: &mut HashMap<i64, feishu_bridge::FeishuTokenCache>,
) -> Option<i64> {
    drain_all_owners_with_stop(
        routes,
        overrides,
        accounts,
        sessions,
        qq_token_caches,
        feishu_token_caches,
        None,
    )
    .await
}

async fn drain_all_owners_with_stop(
    routes: &Arc<NativeRoutes>,
    overrides: &SupervisorOverrides,
    accounts: &mut [DiscoveredAccount],
    sessions: &mut HashMap<(i64, String), ActiveSession>,
    qq_token_caches: &mut HashMap<i64, qq_bridge::QQTokenCache>,
    feishu_token_caches: &mut HashMap<i64, feishu_bridge::FeishuTokenCache>,
    stop: Option<StopSignal<'_>>,
) -> Option<i64> {
    let mut earliest_retry: Option<i64> = None;
    let mut github_owners = HashSet::new();

    for acc in accounts.iter_mut() {
        if stop.is_some_and(StopSignal::is_stopped) {
            break;
        }
        let enabled = acc
            .record
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !enabled {
            continue;
        }
        if acc.channel == "github" {
            if github_owners.insert(acc.owner) {
                let _ = drain_pending_github_events(routes, acc.owner).await;
            }
            continue;
        }
        if account_is_terminal_stopped(&acc.record) {
            continue;
        }
        let retry = drain_outbox_for_channel_with_stop(
            routes,
            overrides,
            acc.owner,
            &acc.channel,
            &mut acc.record,
            sessions,
            qq_token_caches,
            feishu_token_caches,
            stop,
        )
        .await;
        if let Some(at) = retry {
            earliest_retry = Some(earliest_retry.map_or(at, |prev| prev.min(at)));
        }
    }
    earliest_retry
}

/// Drain `u{owner}/outbox-active/{channel}:*` in per-thread `queueSeq` order
/// for one `(owner, channel)`. Public within crate for direct behavioral tests.
#[allow(clippy::too_many_arguments)]
async fn drain_outbox_for_channel_with_stop(
    routes: &NativeRoutes,
    overrides: &SupervisorOverrides,
    owner: i64,
    channel: &str,
    account: &mut Map<String, Value>,
    sessions: &mut HashMap<(i64, String), ActiveSession>,
    qq_token_caches: &mut HashMap<i64, qq_bridge::QQTokenCache>,
    feishu_token_caches: &mut HashMap<i64, feishu_bridge::FeishuTokenCache>,
    stop: Option<StopSignal<'_>>,
) -> Option<i64> {
    let prefix = format!("u{owner}/outbox-active/{channel}:");
    let Some(Ok(index_rows)) =
        run_unless_stopped(stop, store_scan_with(&routes.store, &prefix)).await
    else {
        return None;
    };
    if index_rows.is_empty() {
        return None;
    }

    let mut loaded: Vec<(String, Map<String, Value>, i64, String, i64)> = Vec::new();
    for idx_row in index_rows {
        if stop.is_some_and(StopSignal::is_stopped) {
            return None;
        }
        let Some(index_key) = idx_row
            .get("key")
            .and_then(Value::as_str)
            .map(str::to_owned)
        else {
            continue;
        };
        let index_ver = idx_row.get("version").and_then(Value::as_i64).unwrap_or(0);
        let Some(item_id) = idx_row
            .get("value")
            .and_then(|v| v.get("itemId"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let outbox_key = format!("u{owner}/outbox/{item_id}");
        let get_result =
            run_unless_stopped(stop, store_get_with(&routes.store, &outbox_key)).await?;
        let Ok((Some(item), item_ver)) = get_result else {
            continue;
        };
        let state = item.get("state").and_then(Value::as_str).unwrap_or("");
        if matches!(state, "sent" | "failed" | "discarded") {
            let _ = remove_outbox_active_index(&routes.store, &index_key, index_ver).await;
            continue;
        }
        loaded.push((outbox_key, item, item_ver, index_key, index_ver));
    }

    if loaded.is_empty() {
        return None;
    }

    let item_values: Vec<Value> = loaded
        .iter()
        .map(|(_, item, _, _, _)| Value::Object(item.clone()))
        .collect();
    let groups = outbox::plan_execute_pass(&item_values);

    let mut earliest_retry: Option<i64> = None;

    for group in groups {
        if stop.is_some_and(StopSignal::is_stopped) {
            return earliest_retry;
        }
        for pos in group {
            if stop.is_some_and(StopSignal::is_stopped) {
                return earliest_retry;
            }
            let Some((outbox_key, mut item, mut item_ver, index_key, index_ver)) =
                loaded.get(pos).cloned()
            else {
                continue;
            };

            let now = now_millis();
            if let Some(not_before) = item
                .get("notBeforeMs")
                .and_then(Value::as_i64)
                .filter(|&at| at > now)
            {
                earliest_retry =
                    Some(earliest_retry.map_or(not_before, |prev| prev.min(not_before)));
                break;
            }

            let state = item
                .get("state")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            if state == "unknown"
                && item
                    .get("trackPartSubmission")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
            {
                // Tracked file submissions hold without blind resend (C12).
                break;
            }

            let thread_str = item
                .get("thread")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let Ok(tk) = model::ThreadKey::parse(&thread_str) else {
                settle_terminal_failure(
                    routes,
                    &outbox_key,
                    &item,
                    item_ver,
                    &index_key,
                    index_ver,
                    "invalid_input",
                    "Invalid thread key on outbox item",
                )
                .await;
                continue;
            };
            let Ok(peer) = model::bot_decode(&tk.external_id) else {
                settle_terminal_failure(
                    routes,
                    &outbox_key,
                    &item,
                    item_ver,
                    &index_key,
                    index_ver,
                    "invalid_input",
                    "Invalid encoded peer ID on outbox item",
                )
                .await;
                continue;
            };
            let item_id = item
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();

            // Transition queued -> sending, or run P4 4-rung reconciliation for `unknown`.
            if state == "queued" {
                let claimed =
                    match outbox::transition_claim(&Value::Object(item.clone()), now, None) {
                        Ok(Some(rec)) => Some(rec),
                        _ => None,
                    };
                let Some(mut claimed_map) = claimed else {
                    break;
                };
                claimed_map.insert("updatedAtMs".to_owned(), json!(now));
                match store_put_with(&routes.store, &outbox_key, claimed_map.clone(), item_ver)
                    .await
                {
                    Ok(ver) => {
                        item = claimed_map;
                        item_ver = ver;
                    }
                    Err(_) => break,
                }
            } else if state == "unknown" {
                // P4 Rung 1 & 2: query protocol adapter `lookup` / `history` for positive proof.
                if let Some(handle) = overrides.protocol_handles.get(&(owner, channel.to_owned())) {
                    let attempt_at_ms =
                        item.get("attemptAtMs").and_then(Value::as_i64).unwrap_or(0);
                    if let Some(ext_id) = handle
                        .reconcile_unknown(&tk.kind, &peer, &item_id, attempt_at_ms)
                        .await
                    {
                        let mut reconciled = item.clone();
                        reconciled.insert("state".to_owned(), json!("sent"));
                        reconciled.insert("error".to_owned(), Value::Null);
                        reconciled.insert(
                            "externalId".to_owned(),
                            if ext_id.is_empty() {
                                Value::Null
                            } else {
                                json!(ext_id)
                            },
                        );
                        reconciled.remove("errorDetail");
                        reconciled.insert("updatedAtMs".to_owned(), json!(now_millis()));
                        if store_put_with(&routes.store, &outbox_key, reconciled, item_ver)
                            .await
                            .is_ok()
                        {
                            let _ =
                                remove_outbox_active_index(&routes.store, &index_key, index_ver)
                                    .await;
                        }
                        continue;
                    }
                }

                // P4 Rung 3: idempotent platform-side dedup retry (QQ passive window with `qq_msg_seq`).
                let allow_idempotent_retry = if channel == "qq" {
                    let thread_rec =
                        store_get_with(&routes.store, &format!("u{owner}/thread/{thread_str}"))
                            .await
                            .ok()
                            .and_then(|(rec, _)| rec)
                            .unwrap_or_default();
                    let bot_reply = thread_rec.get("botReply").cloned().unwrap_or(Value::Null);
                    platforms::qq_passive_allowed(&tk.kind, &bot_reply, now_seconds())
                } else {
                    false
                };

                if allow_idempotent_retry {
                    let mut reclaimed = item.clone();
                    reclaimed.insert("state".to_owned(), json!("sending"));
                    reclaimed.insert("attemptAtMs".to_owned(), json!(now));
                    reclaimed.insert("updatedAtMs".to_owned(), json!(now));
                    reclaimed.remove("notBeforeMs");
                    reclaimed.remove("errorDetail");
                    match store_put_with(&routes.store, &outbox_key, reclaimed.clone(), item_ver)
                        .await
                    {
                        Ok(ver) => {
                            item = reclaimed;
                            item_ver = ver;
                        }
                        Err(_) => break,
                    }
                } else {
                    // P4 Rung 4: hold ONLY this thread without blind resend; owner may
                    // explicitly retry via `POST /api/v4/channels/outbox/{id}/retry`.
                    break;
                }
            } else if state != "sending" {
                break;
            }

            let text = item
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();

            // Registry-driven platform byte limit (semantic chunking preserves code fences & lists).
            let max_bytes = registry::lookup(channel).and_then(|spec| spec.max_text_bytes);

            let outcome = send_item_with_chunking(
                routes,
                overrides,
                owner,
                channel,
                account,
                &outbox_key,
                &mut item,
                &mut item_ver,
                &thread_str,
                &tk.kind,
                &peer,
                &item_id,
                &text,
                max_bytes,
                sessions,
                qq_token_caches,
                feishu_token_caches,
            )
            .await;

            match outcome {
                SendOutcome::Sent {
                    external_id,
                    updated_reply,
                } => {
                    if let Some(reply) = updated_reply {
                        update_thread_bot_reply(&routes.store, owner, &thread_str, reply).await;
                    }
                    if let Ok(Some(mut next)) = outbox::transition_settle_send(
                        &Value::Object(item.clone()),
                        &json!({
                            "ok": true,
                            "externalId": external_id,
                            "clientId": item_id,
                        }),
                    ) {
                        next.insert("updatedAtMs".to_owned(), json!(now_millis()));
                        if store_put_with(&routes.store, &outbox_key, next, item_ver)
                            .await
                            .is_ok()
                        {
                            let _ =
                                remove_outbox_active_index(&routes.store, &index_key, index_ver)
                                    .await;
                        }
                    }
                }
                SendOutcome::Deferred {
                    code,
                    retry_after_ms,
                    detail,
                } => {
                    if let Ok(Some(mut next)) = outbox::transition_defer(
                        &Value::Object(item.clone()),
                        &code,
                        now_millis(),
                        retry_after_ms,
                    ) {
                        if !detail.is_empty() {
                            next.insert("errorDetail".to_owned(), json!(detail));
                        }
                        next.insert("updatedAtMs".to_owned(), json!(now_millis()));
                        if let Some(at) = next.get("notBeforeMs").and_then(Value::as_i64) {
                            earliest_retry = Some(earliest_retry.map_or(at, |prev| prev.min(at)));
                        }
                        let _ = store_put_with(&routes.store, &outbox_key, next, item_ver).await;
                    }
                    // Hold only this thread until retry time (C5/P4).
                    break;
                }
                SendOutcome::AuthFailed { detail } => {
                    // Stop active session first so an in-flight poll cannot race and
                    // overwrite `needs_login`, keep item `queued`, then record `needs_login`.
                    if let Some(session) = sessions.remove(&(owner, channel.to_owned())) {
                        session.stop_and_join().await;
                    }
                    let moment = now_millis();
                    if let Ok(Some(mut next)) = outbox::transition_defer(
                        &Value::Object(item.clone()),
                        "not_connected",
                        moment,
                        None,
                    ) {
                        if !detail.is_empty() {
                            next.insert("errorDetail".to_owned(), json!(&detail));
                        }
                        next.insert("updatedAtMs".to_owned(), json!(moment));
                        let _ = store_put_with(&routes.store, &outbox_key, next, item_ver).await;
                    }
                    let account_key = format!("u{owner}/account/{channel}");
                    let binding = account_binding(account);
                    set_account_status_if_matches(
                        &routes.store,
                        &account_key,
                        Some(&binding),
                        "needs_login",
                        &detail,
                        false,
                    )
                    .await;
                    // Update the live in-memory account record immediately so the
                    // next 1 s outbox tick neither drains nor respawns this channel
                    // before the 30 s reconcile tick runs.
                    let (_, updated) = runtime::set_status_apply(
                        &Value::Object(account.clone()),
                        "needs_login",
                        &detail,
                        None,
                        moment,
                    );
                    if let Some(updated_map) = updated.as_object().cloned() {
                        *account = updated_map;
                    }
                    return earliest_retry;
                }
                SendOutcome::Failed { code, detail } => {
                    settle_terminal_failure(
                        routes,
                        &outbox_key,
                        &item,
                        item_ver,
                        &index_key,
                        index_ver,
                        &code,
                        &detail,
                    )
                    .await;
                    // Definite refusal never blocks later items in the same thread (C5).
                }
                SendOutcome::Unknown { detail } => {
                    if let Ok(Some(mut next)) = outbox::transition_settle_send(
                        &Value::Object(item.clone()),
                        &json!({
                            "ok": false,
                            "error": { "code": "unknown", "message": detail }
                        }),
                    ) {
                        next.insert("updatedAtMs".to_owned(), json!(now_millis()));
                        let _ = store_put_with(&routes.store, &outbox_key, next, item_ver).await;
                    }
                    break;
                }
            }
        }
    }

    earliest_retry
}

#[allow(clippy::too_many_arguments)]
async fn send_item_with_chunking(
    routes: &NativeRoutes,
    overrides: &SupervisorOverrides,
    owner: i64,
    channel: &str,
    account: &Map<String, Value>,
    outbox_key: &str,
    item: &mut Map<String, Value>,
    item_ver: &mut i64,
    thread_str: &str,
    kind: &str,
    peer: &str,
    item_id: &str,
    text: &str,
    max_bytes: Option<usize>,
    sessions: &HashMap<(i64, String), ActiveSession>,
    qq_token_caches: &mut HashMap<i64, qq_bridge::QQTokenCache>,
    feishu_token_caches: &mut HashMap<i64, feishu_bridge::FeishuTokenCache>,
) -> SendOutcome {
    let needs_chunking = max_bytes.is_some_and(|limit| text.len() > limit);
    if !needs_chunking {
        return dispatch_single_send(
            routes,
            overrides,
            owner,
            channel,
            account,
            thread_str,
            kind,
            peer,
            text,
            item_id,
            sessions,
            qq_token_caches,
            feishu_token_caches,
        )
        .await;
    }
    let limit = max_bytes.expect("checked");
    let mut chunks: Vec<Value> = item
        .get("textChunks")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if chunks.is_empty() {
        let Ok(ends) = outbox::semantic_chunk_ends(text, limit) else {
            return SendOutcome::Failed {
                code: "invalid_input".to_owned(),
                detail: "Text could not be split within platform byte limit".to_owned(),
            };
        };
        chunks = ends
            .into_iter()
            .map(|end| json!({"end": end, "state": "pending", "externalId": Value::Null}))
            .collect();
        item.insert("textChunks".to_owned(), Value::Array(chunks.clone()));
        item.insert("updatedAtMs".to_owned(), json!(now_millis()));
        if let Ok(ver) = store_put_with(&routes.store, outbox_key, item.clone(), *item_ver).await {
            *item_ver = ver;
        }
    }

    let mut last_ext = String::new();
    let mut last_reply: Option<Value> = None;
    for idx in 0..chunks.len() {
        if chunks[idx].get("state").and_then(Value::as_str) == Some("sent") {
            continue;
        }
        let slice = outbox::chunk_text_slice(text, &chunks, idx);
        let marker = outbox::chunk_marker(item_id, idx);
        let outcome = dispatch_single_send(
            routes,
            overrides,
            owner,
            channel,
            account,
            thread_str,
            kind,
            peer,
            &slice,
            &marker,
            sessions,
            qq_token_caches,
            feishu_token_caches,
        )
        .await;
        match outcome {
            SendOutcome::Sent {
                external_id,
                updated_reply,
            } => {
                chunks[idx]["state"] = json!("sent");
                chunks[idx]["externalId"] = if external_id.is_empty() {
                    Value::Null
                } else {
                    json!(external_id.clone())
                };
                if !external_id.is_empty() {
                    last_ext = external_id;
                }
                if let Some(reply) = updated_reply {
                    last_reply = Some(reply);
                }
                item.insert("textChunks".to_owned(), Value::Array(chunks.clone()));
                item.insert("updatedAtMs".to_owned(), json!(now_millis()));
                if let Ok(ver) =
                    store_put_with(&routes.store, outbox_key, item.clone(), *item_ver).await
                {
                    *item_ver = ver;
                }
            }
            other => return other,
        }
    }
    SendOutcome::Sent {
        external_id: last_ext,
        updated_reply: last_reply,
    }
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_single_send(
    routes: &NativeRoutes,
    overrides: &SupervisorOverrides,
    owner: i64,
    channel: &str,
    account: &Map<String, Value>,
    thread_str: &str,
    kind: &str,
    peer: &str,
    text: &str,
    marker: &str,
    sessions: &HashMap<(i64, String), ActiveSession>,
    qq_token_caches: &mut HashMap<i64, qq_bridge::QQTokenCache>,
    feishu_token_caches: &mut HashMap<i64, feishu_bridge::FeishuTokenCache>,
) -> SendOutcome {
    if let Some(handle) = overrides.protocol_handles.get(&(owner, channel.to_owned())) {
        let format = registry::render_format_for_channel(channel).as_str();
        return handle.send_text(kind, peer, text, format, marker).await;
    }
    match channel {
        "wechat" => {
            wechat_bridge::send_outbox_text(
                routes,
                owner,
                account,
                thread_str,
                kind,
                peer,
                text,
                marker,
                overrides.wechat_api_base.as_deref(),
            )
            .await
        }
        "wecom" => match sessions
            .get(&(owner, "wecom".to_owned()))
            .and_then(|s| s.wecom_handle.as_ref())
        {
            Some(handle) => {
                handle
                    .send_markdown_with_marker(kind, peer, text, marker)
                    .await
            }
            None => SendOutcome::Deferred {
                code: "not_connected".to_owned(),
                retry_after_ms: None,
                detail: "The 企业微信 connection is not up".to_owned(),
            },
        },
        "qq" => {
            let cache = sessions
                .get(&(owner, "qq".to_owned()))
                .and_then(|s| s.qq_tokens.clone())
                .unwrap_or_else(|| qq_token_caches.entry(owner).or_default().clone());
            qq_bridge::send_outbox_text(
                routes,
                owner,
                account,
                &cache,
                thread_str,
                kind,
                peer,
                text,
                marker,
                overrides.qq_endpoints.as_ref(),
            )
            .await
        }
        "feishu" => {
            let cache = sessions
                .get(&(owner, "feishu".to_owned()))
                .and_then(|s| s.feishu_tokens.clone())
                .unwrap_or_else(|| feishu_token_caches.entry(owner).or_default().clone());
            let ep = overrides
                .feishu_endpoints
                .clone()
                .or_else(|| routes.feishu_endpoints_override());
            feishu_bridge::send_outbox_message(
                routes,
                account,
                &cache,
                kind,
                peer,
                text,
                marker,
                ep.as_ref(),
            )
            .await
        }
        "telegram" => {
            let ep = overrides
                .telegram_endpoints
                .clone()
                .or_else(|| routes.telegram_endpoints_override());
            telegram_bridge::send_outbox_text(routes, account, peer, text, ep.as_ref()).await
        }
        "webhook" => {
            webhook_bridge::send_outbox_message(
                routes,
                account,
                thread_str,
                peer,
                text,
                marker,
                overrides.webhook_target_url.as_deref(),
            )
            .await
        }
        _ => SendOutcome::Failed {
            code: "unsupported_target".to_owned(),
            detail: format!("Unsupported channel {channel} for bot outbox drainer"),
        },
    }
}

#[allow(clippy::too_many_arguments)]
async fn settle_terminal_failure(
    routes: &NativeRoutes,
    outbox_key: &str,
    item: &Map<String, Value>,
    item_ver: i64,
    index_key: &str,
    index_ver: i64,
    code: &str,
    detail: &str,
) {
    let mut next = if let Ok(Some(settled)) = outbox::transition_settle_send(
        &Value::Object(item.clone()),
        &json!({
            "ok": false,
            "error": { "code": code, "message": detail }
        }),
    ) {
        settled
    } else {
        item.clone()
    };
    // Ensure definite refusal lands in `failed` even if code isn't in DEFINITE_SEND_FAILURES.
    next.insert("state".to_owned(), json!("failed"));
    next.insert("error".to_owned(), json!(code));
    next.insert("errorDetail".to_owned(), json!(detail));
    next.insert("updatedAtMs".to_owned(), json!(now_millis()));
    if store_put_with(&routes.store, outbox_key, next, item_ver)
        .await
        .is_ok()
    {
        let _ = remove_outbox_active_index(&routes.store, index_key, index_ver).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_account_key_discovers_multi_owner_accounts_and_rejects_noise() {
        assert_eq!(
            parse_account_key("u1/account/wechat"),
            Some((1, "wechat".into()))
        );
        assert_eq!(
            parse_account_key("u42/account/wecom"),
            Some((42, "wecom".into()))
        );
        assert_eq!(parse_account_key("u7/account/qq"), Some((7, "qq".into())));
        assert_eq!(
            parse_account_key("u8/account/feishu"),
            Some((8, "feishu".into()))
        );
        assert_eq!(
            parse_account_key("u9/account/telegram"),
            Some((9, "telegram".into()))
        );
        assert_eq!(
            parse_account_key("u10/account/webhook"),
            Some((10, "webhook".into()))
        );
        assert_eq!(
            parse_account_key("u99/account/github"),
            Some((99, "github".into()))
        );
        assert_eq!(parse_account_key("u0/account/wechat"), None);
        assert_eq!(parse_account_key("u1/account/dx"), None);
        assert_eq!(parse_account_key("u1/thread/wechat:uid:abc"), None);
        assert_eq!(parse_account_key("other/account/wechat"), None);
    }

    #[derive(Default)]
    struct FaultStoreState {
        records: BTreeMap<(String, String), (Value, i64)>,
        fail_scan: bool,
        fail_get_keys: HashSet<String>,
    }

    #[derive(Default)]
    struct FaultChannelStore {
        state: std::sync::Mutex<FaultStoreState>,
        changed: Arc<Notify>,
    }

    impl FaultChannelStore {
        fn new() -> Arc<Self> {
            Arc::new(Self::default())
        }

        fn seed(&self, key: &str, value: Value) {
            let mut st = self.state.lock().unwrap();
            st.records.insert(
                (super::super::CHANNELS_NAMESPACE.to_owned(), key.to_owned()),
                (value, 1),
            );
            self.changed.notify_waiters();
        }

        fn remove(&self, key: &str) {
            let mut st = self.state.lock().unwrap();
            st.records
                .remove(&(super::super::CHANNELS_NAMESPACE.to_owned(), key.to_owned()));
        }

        fn get(&self, key: &str) -> Option<Value> {
            self.state
                .lock()
                .unwrap()
                .records
                .get(&(super::super::CHANNELS_NAMESPACE.to_owned(), key.to_owned()))
                .map(|(v, _)| v.clone())
        }

        fn set_fail_scan(&self, fail: bool) {
            self.state.lock().unwrap().fail_scan = fail;
        }

        fn set_fail_get_keys(&self, keys: &[&str]) {
            let mut st = self.state.lock().unwrap();
            st.fail_get_keys = keys.iter().map(|k| (*k).to_owned()).collect();
        }
    }

    impl crate::routes::ApiStoragePort for FaultChannelStore {
        fn query(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            let st = self.state.lock().unwrap();
            match operation {
                "record.list" => {
                    if st.fail_scan {
                        return Err(RouteStorageError::new(
                            "database_unavailable",
                            "simulated scan outage",
                            true,
                            Some(100),
                            None,
                        ));
                    }
                    let ns = payload
                        .get("namespace")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let prefix = payload.get("prefix").and_then(Value::as_str).unwrap_or("");
                    let after = payload
                        .get("after_key")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let include_value = payload
                        .get("include_value")
                        .and_then(Value::as_bool)
                        .unwrap_or(true);
                    let limit =
                        payload.get("limit").and_then(Value::as_u64).unwrap_or(1000) as usize;
                    let mut rows: Vec<Value> = st
                        .records
                        .iter()
                        .filter(|((row_ns, key), _)| {
                            row_ns == ns
                                && key.starts_with(prefix)
                                && (after.is_empty() || key.as_str() > after)
                        })
                        .map(|((_, key), (val, ver))| {
                            if include_value {
                                json!({ "key": key, "value": val, "version": ver })
                            } else {
                                json!({ "key": key, "version": ver })
                            }
                        })
                        .collect();
                    rows.truncate(limit);
                    Ok(Value::Array(rows))
                }
                "record.get" => {
                    let ns = payload
                        .get("namespace")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let key = payload.get("key").and_then(Value::as_str).unwrap_or("");
                    if st.fail_get_keys.contains(key) {
                        return Err(RouteStorageError::new(
                            "database_timeout",
                            "simulated single-key read timeout",
                            true,
                            Some(50),
                            None,
                        ));
                    }
                    Ok(st
                        .records
                        .get(&(ns.to_owned(), key.to_owned()))
                        .map(|(val, ver)| json!({ "key": key, "value": val, "version": ver }))
                        .unwrap_or(Value::Null))
                }
                _ => Ok(Value::Null),
            }
        }

        fn command(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            let mut st = self.state.lock().unwrap();
            match operation {
                "record.put" => {
                    let ns = payload
                        .get("namespace")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let key = payload
                        .get("key")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let expected = payload
                        .get("expected_version")
                        .and_then(Value::as_i64)
                        .unwrap_or(0);
                    let val = payload.get("value").cloned().unwrap_or(Value::Null);
                    let cur = st
                        .records
                        .get(&(ns.clone(), key.clone()))
                        .map(|(_, v)| *v)
                        .unwrap_or(0);
                    if cur != expected {
                        return Err(RouteStorageError::new(
                            "database_conflict",
                            "version mismatch",
                            false,
                            None,
                            None,
                        ));
                    }
                    let next = cur + 1;
                    st.records.insert((ns, key.clone()), (val.clone(), next));
                    self.changed.notify_waiters();
                    Ok(json!({ "key": key, "value": val, "version": next }))
                }
                "record.delete" => {
                    let ns = payload
                        .get("namespace")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let key = payload
                        .get("key")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    st.records.remove(&(ns, key));
                    self.changed.notify_waiters();
                    Ok(json!({ "deleted": true }))
                }
                _ => Ok(json!({ "ok": true })),
            }
        }
    }

    fn telegram_account_record(cred_name: &str, enabled: bool, state: &str) -> Value {
        json!({
            "channel": "telegram",
            "enabled": enabled,
            "appId": "@tofu_test_bot",
            "credential": { "name": cred_name, "managed": true },
            "status": { "state": state, "detail": "" },
        })
    }

    fn dummy_live_session(record: &Map<String, Value>) -> ActiveSession {
        let (stop_tx, stop_rx) = oneshot::channel();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let task = tokio::spawn(async move {
            let _ = stop_rx.await;
        });
        ActiveSession {
            binding: account_binding(record),
            stop_tx: Some(stop_tx),
            stop_flag,
            task,
            wecom_handle: None,
            qq_tokens: None,
            feishu_tokens: None,
        }
    }

    async fn dummy_finished_session(record: &Map<String, Value>) -> ActiveSession {
        let (stop_tx, _) = oneshot::channel();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let task = tokio::spawn(async {});
        while !task.is_finished() {
            tokio::task::yield_now().await;
        }
        ActiveSession {
            binding: account_binding(record),
            stop_tx: Some(stop_tx),
            stop_flag,
            task,
            wecom_handle: None,
            qq_tokens: None,
            feishu_tokens: None,
        }
    }

    fn seed_queued_outbox(
        store: &FaultChannelStore,
        owner: i64,
        channel: &str,
        peer: &str,
        id: &str,
    ) {
        let encoded = model::bot_encode(peer).unwrap();
        let thread = format!("{channel}:uid:{encoded}");
        let now = now_millis();
        store.seed(
            &format!("u{owner}/outbox/{id}"),
            json!({
                "id": id,
                "thread": thread,
                "state": "queued",
                "text": "hello",
                "queueSeq": 1,
                "attempts": 0,
                "createdAtMs": now,
                "updatedAtMs": now,
                "idempotencyKey": format!("idem-{id}"),
            }),
        );
        store.seed(
            &format!("u{owner}/outbox-active/{thread}/{:020}-{id}", 1),
            json!({ "itemId": id }),
        );
    }

    async fn spawn_telegram_mock<F>(handler: F) -> String
    where
        F: Fn(&str) -> (u16, Value) + Send + Sync + 'static,
    {
        use bytes::Bytes;
        use http_body_util::Full;
        use hyper::server::conn::http1;
        use hyper::service::service_fn;
        use hyper_util::rt::TokioIo;
        use std::convert::Infallible;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handler = Arc::new(handler);
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let h = Arc::clone(&handler);
                tokio::spawn(async move {
                    let svc = service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                        let h = Arc::clone(&h);
                        async move {
                            let path = req.uri().path().to_owned();
                            let (status, body) = h(&path);
                            let bytes =
                                serde_json::to_vec(&body).unwrap_or_else(|_| b"{}".to_vec());
                            Ok::<_, Infallible>(
                                hyper::Response::builder()
                                    .status(status)
                                    .header("content-type", "application/json")
                                    .body(Full::new(Bytes::from(bytes)))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn discover_accounts_storage_error_retains_active_sessions_and_isolates_partial_reads() {
        let tmp = tempfile::tempdir().unwrap();
        let store = FaultChannelStore::new();
        let routes =
            NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn crate::routes::ApiStoragePort>)
                .with_data_dir(tmp.path());

        store.seed(
            "u1/account/telegram",
            telegram_account_record("tg.u1", true, "connected"),
        );
        store.seed(
            "u2/account/telegram",
            telegram_account_record("tg.u2", true, "connected"),
        );

        let mut current = discover_accounts(&routes, &[]).await.unwrap();
        assert_eq!(current.len(), 2);

        let mut sessions = HashMap::new();
        sessions.insert(
            (1, "telegram".to_owned()),
            dummy_live_session(&current[0].record),
        );
        sessions.insert(
            (2, "telegram".to_owned()),
            dummy_live_session(&current[1].record),
        );
        let overrides = SupervisorOverrides::default();
        let mut qq_caches = HashMap::new();
        let mut feishu_caches = HashMap::new();

        // Full scan failure returns Err and keeps every live session & cached account intact.
        store.set_fail_scan(true);
        assert!(discover_accounts(&routes, &current).await.is_err());
        run_reconcile_pass(
            &routes,
            &overrides,
            &mut current,
            &mut sessions,
            &mut qq_caches,
            &mut feishu_caches,
        )
        .await;
        assert_eq!(current.len(), 2);
        assert!(sessions.contains_key(&(1, "telegram".to_owned())));
        assert!(sessions.contains_key(&(2, "telegram".to_owned())));
        assert!(!sessions[&(1, "telegram".to_owned())]
            .stop_flag
            .load(Ordering::Acquire));
        assert!(!sessions[&(2, "telegram".to_owned())]
            .stop_flag
            .load(Ordering::Acquire));

        // Partial per-account read failure retains u1's cached record and keeps u2 fresh.
        store.set_fail_scan(false);
        store.set_fail_get_keys(&["u1/account/telegram"]);
        store.seed(
            "u2/account/telegram",
            json!({
                "channel": "telegram",
                "enabled": true,
                "appId": "@tofu_test_bot",
                "credential": { "name": "tg.u2", "managed": true },
                "status": { "state": "connected", "detail": "fresh" },
            }),
        );
        run_reconcile_pass(
            &routes,
            &overrides,
            &mut current,
            &mut sessions,
            &mut qq_caches,
            &mut feishu_caches,
        )
        .await;
        assert_eq!(current.len(), 2);
        assert!(sessions.contains_key(&(1, "telegram".to_owned())));
        assert!(sessions.contains_key(&(2, "telegram".to_owned())));
        let u2 = current.iter().find(|a| a.owner == 2).unwrap();
        assert_eq!(u2.record["status"]["detail"], "fresh");

        for (_, s) in sessions.drain() {
            s.stop_and_join().await;
        }
    }

    #[tokio::test]
    async fn reaped_session_with_terminal_state_or_read_error_is_not_respawned_on_outbox_pass() {
        let tmp = tempfile::tempdir().unwrap();
        let store = FaultChannelStore::new();
        let routes =
            NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn crate::routes::ApiStoragePort>)
                .with_data_dir(tmp.path());
        crate::routes::fernet::vault_set_entry(&routes.config_dir(), "tg.u1", "tok1", None)
            .ok()
            .expect("vault set");
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_c = Arc::clone(&hits);
        let api_base = spawn_telegram_mock(move |_| {
            hits_c.fetch_add(1, Ordering::SeqCst);
            (200, json!({ "ok": true, "result": [] }))
        })
        .await;
        let overrides = SupervisorOverrides {
            telegram_endpoints: Some(telegram_bridge::TelegramEndpoints { api_base }),
            ..Default::default()
        };
        let mut qq_caches = HashMap::new();
        let mut feishu_caches = HashMap::new();

        for terminal_state in ["needs_login", "kicked", "logged_out"] {
            let stale = telegram_account_record("tg.u1", true, "connected");
            let stale_map = stale.as_object().unwrap().clone();
            store.seed("u1/account/telegram", stale);
            let mut current = vec![DiscoveredAccount {
                owner: 1,
                channel: "telegram".to_owned(),
                record: stale_map.clone(),
            }];
            let mut sessions = HashMap::new();
            sessions.insert(
                (1, "telegram".to_owned()),
                dummy_finished_session(&stale_map).await,
            );
            // Simulate bridge persisting terminal state and exiting without notifying config_wake.
            store.seed(
                "u1/account/telegram",
                telegram_account_record("tg.u1", true, terminal_state),
            );

            run_outbox_pass(
                &routes,
                &overrides,
                true,
                &mut current,
                &mut sessions,
                &mut qq_caches,
                &mut feishu_caches,
            )
            .await;
            assert!(
                !sessions.contains_key(&(1, "telegram".to_owned())),
                "session in {terminal_state} must not be respawned on outbox pass"
            );
            assert_eq!(current[0].record["status"]["state"], terminal_state);
        }

        // Disabled account after exit is not respawned.
        let stale_map = telegram_account_record("tg.u1", true, "connected")
            .as_object()
            .unwrap()
            .clone();
        store.seed(
            "u1/account/telegram",
            telegram_account_record("tg.u1", false, "disabled"),
        );
        let mut current = vec![DiscoveredAccount {
            owner: 1,
            channel: "telegram".to_owned(),
            record: stale_map.clone(),
        }];
        let mut sessions = HashMap::new();
        sessions.insert(
            (1, "telegram".to_owned()),
            dummy_finished_session(&stale_map).await,
        );
        run_outbox_pass(
            &routes,
            &overrides,
            true,
            &mut current,
            &mut sessions,
            &mut qq_caches,
            &mut feishu_caches,
        )
        .await;
        assert!(sessions.is_empty());

        // Read error while refreshing a reaped account fails closed (no respawn),
        // while keeping a healthy sibling session untouched.
        store.seed(
            "u1/account/telegram",
            telegram_account_record("tg.u1", true, "connected"),
        );
        let u2_map = telegram_account_record("tg.u2", true, "connected")
            .as_object()
            .unwrap()
            .clone();
        store.seed("u2/account/telegram", Value::Object(u2_map.clone()));
        store.set_fail_get_keys(&["u1/account/telegram"]);
        let mut current = vec![
            DiscoveredAccount {
                owner: 1,
                channel: "telegram".to_owned(),
                record: stale_map.clone(),
            },
            DiscoveredAccount {
                owner: 2,
                channel: "telegram".to_owned(),
                record: u2_map.clone(),
            },
        ];
        sessions.insert(
            (1, "telegram".to_owned()),
            dummy_finished_session(&stale_map).await,
        );
        sessions.insert((2, "telegram".to_owned()), dummy_live_session(&u2_map));
        run_outbox_pass(
            &routes,
            &overrides,
            true,
            &mut current,
            &mut sessions,
            &mut qq_caches,
            &mut feishu_caches,
        )
        .await;
        assert!(!sessions.contains_key(&(1, "telegram".to_owned())));
        assert!(sessions.contains_key(&(2, "telegram".to_owned())));
        assert!(current.iter().all(|a| a.owner != 1));
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        store.set_fail_get_keys(&[]);
        store.remove("u2/account/telegram");
        for (_, s) in sessions.drain() {
            s.stop_and_join().await;
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn supervisor_loop_does_not_respawn_bridge_after_needs_login_exit_on_outbox_wake() {
        let tmp = tempfile::tempdir().unwrap();
        let store = FaultChannelStore::new();
        let routes =
            NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn crate::routes::ApiStoragePort>)
                .with_data_dir(tmp.path());
        crate::routes::fernet::vault_set_entry(&routes.config_dir(), "tg.loop", "bad-tok", None)
            .ok()
            .expect("vault set");
        store.seed(
            "u1/account/telegram",
            telegram_account_record("tg.loop", true, "disconnected"),
        );

        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_c = Arc::clone(&hits);
        let api_base = spawn_telegram_mock(move |_| {
            hits_c.fetch_add(1, Ordering::SeqCst);
            (401, json!({ "ok": false, "description": "Unauthorized" }))
        })
        .await;
        let supervisor = start_with_overrides(
            Arc::clone(&routes),
            SupervisorOverrides {
                telegram_endpoints: Some(telegram_bridge::TelegramEndpoints { api_base }),
                ..Default::default()
            },
        );

        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if store
                    .get("u1/account/telegram")
                    .and_then(|v| {
                        v.pointer("/status/state")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    })
                    .as_deref()
                    == Some("needs_login")
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("telegram bridge wrote needs_login after 401");

        // Trigger multiple outbox wakes after the bridge exits; it must never respawn.
        for _ in 0..3 {
            tokio::time::sleep(Duration::from_millis(30)).await;
            routes.channel_outbox_wake().notify_one();
        }
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        supervisor.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn auth_failed_updates_current_accounts_and_prevents_next_tick_drain_or_respawn() {
        let tmp = tempfile::tempdir().unwrap();
        let store = FaultChannelStore::new();
        let routes =
            NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn crate::routes::ApiStoragePort>)
                .with_data_dir(tmp.path());
        crate::routes::fernet::vault_set_entry(&routes.config_dir(), "tg.auth", "expired", None)
            .ok()
            .expect("vault set");
        store.seed(
            "u1/account/telegram",
            telegram_account_record("tg.auth", true, "connected"),
        );
        seed_queued_outbox(&store, 1, "telegram", "12345", "ob-auth-1");

        let send_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let send_hits_c = Arc::clone(&send_hits);
        let api_base = spawn_telegram_mock(move |_| {
            send_hits_c.fetch_add(1, Ordering::SeqCst);
            (401, json!({ "ok": false, "description": "Unauthorized" }))
        })
        .await;
        let overrides = SupervisorOverrides {
            telegram_endpoints: Some(telegram_bridge::TelegramEndpoints { api_base }),
            ..Default::default()
        };

        let mut current = discover_accounts(&routes, &[]).await.unwrap();
        let mut sessions = HashMap::new();
        sessions.insert(
            (1, "telegram".to_owned()),
            dummy_live_session(&current[0].record),
        );
        let mut qq_caches = HashMap::new();
        let mut feishu_caches = HashMap::new();

        let _ = drain_all_owners(
            &routes,
            &overrides,
            &mut current,
            &mut sessions,
            &mut qq_caches,
            &mut feishu_caches,
        )
        .await;

        assert_eq!(send_hits.load(Ordering::SeqCst), 1);
        assert!(
            sessions.is_empty(),
            "active session must be stopped on AuthFailed"
        );
        assert_eq!(current[0].record["status"]["state"], "needs_login");
        assert_eq!(
            store.get("u1/account/telegram").unwrap()["status"]["state"],
            "needs_login"
        );
        let item = store.get("u1/outbox/ob-auth-1").unwrap();
        assert_eq!(item["state"], "queued");
        assert_eq!(item["error"], "not_connected");

        // Next tick (reconcile + drain using cached `current`) must neither respawn nor re-send.
        reconcile_sessions(
            &routes,
            &overrides,
            &mut current,
            &mut sessions,
            &mut qq_caches,
            &mut feishu_caches,
        )
        .await;
        let _ = drain_all_owners(
            &routes,
            &overrides,
            &mut current,
            &mut sessions,
            &mut qq_caches,
            &mut feishu_caches,
        )
        .await;
        assert!(sessions.is_empty());
        assert_eq!(send_hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn deferred_outcome_preserves_error_detail_on_outbox_item() {
        let tmp = tempfile::tempdir().unwrap();
        let store = FaultChannelStore::new();
        let routes =
            NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn crate::routes::ApiStoragePort>)
                .with_data_dir(tmp.path());
        store.seed(
            "u1/account/wecom",
            json!({
                "channel": "wecom",
                "enabled": true,
                "appId": "bot-1",
                "credential": { "name": "wecom.u1", "managed": true },
                "status": { "state": "disconnected", "detail": "" },
            }),
        );
        seed_queued_outbox(&store, 1, "wecom", "user-1", "ob-defer-wecom");

        let mut current = discover_accounts(&routes, &[]).await.unwrap();
        let mut sessions = HashMap::new();
        let mut qq_caches = HashMap::new();
        let mut feishu_caches = HashMap::new();
        let _ = drain_all_owners(
            &routes,
            &SupervisorOverrides::default(),
            &mut current,
            &mut sessions,
            &mut qq_caches,
            &mut feishu_caches,
        )
        .await;
        let wecom_item = store.get("u1/outbox/ob-defer-wecom").unwrap();
        assert_eq!(wecom_item["state"], "queued");
        assert_eq!(wecom_item["error"], "not_connected");
        assert_eq!(
            wecom_item["errorDetail"],
            "The 企业微信 connection is not up"
        );

        // Also check HTTP 429 deferral from Telegram preserves provider detail and retry delay.
        crate::routes::fernet::vault_set_entry(&routes.config_dir(), "tg.429", "tok-429", None)
            .ok()
            .expect("vault set");
        store.seed(
            "u2/account/telegram",
            telegram_account_record("tg.429", true, "connected"),
        );
        seed_queued_outbox(&store, 2, "telegram", "999", "ob-defer-tg");
        let api_base = spawn_telegram_mock(|_| {
            (
                429,
                json!({
                    "ok": false,
                    "description": "Too Many Requests: retry after 3",
                    "parameters": { "retry_after": 3 }
                }),
            )
        })
        .await;
        let overrides = SupervisorOverrides {
            telegram_endpoints: Some(telegram_bridge::TelegramEndpoints { api_base }),
            ..Default::default()
        };
        let mut tg_accounts = discover_accounts(&routes, &[]).await.unwrap();
        tg_accounts.retain(|a| a.owner == 2);
        let retry_at = drain_all_owners(
            &routes,
            &overrides,
            &mut tg_accounts,
            &mut sessions,
            &mut qq_caches,
            &mut feishu_caches,
        )
        .await;
        assert!(retry_at.is_some());
        let tg_item = store.get("u2/outbox/ob-defer-tg").unwrap();
        assert_eq!(tg_item["state"], "queued");
        assert_eq!(tg_item["error"], "rate_limited");
        assert!(
            tg_item["errorDetail"]
                .as_str()
                .is_some_and(|d| !d.is_empty()),
            "expected non-empty errorDetail on deferred outbox item, got {tg_item}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shutdown_stops_multiple_sessions_concurrently() {
        let count = 4usize;
        let barrier = Arc::new(tokio::sync::Barrier::new(count));
        let stopped_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut sessions = Vec::with_capacity(count);
        for _ in 0..count {
            let (stop_tx, stop_rx) = oneshot::channel();
            let stop_flag = Arc::new(AtomicBool::new(false));
            let barrier = Arc::clone(&barrier);
            let stopped_count = Arc::clone(&stopped_count);
            let task = tokio::spawn(async move {
                let _ = stop_rx.await;
                // All 4 sessions must be signalled concurrently to pass this barrier
                // without hitting the 3s per-session timeout.
                barrier.wait().await;
                tokio::time::sleep(Duration::from_millis(40)).await;
                stopped_count.fetch_add(1, Ordering::SeqCst);
            });
            sessions.push(ActiveSession {
                binding: Value::Null,
                stop_tx: Some(stop_tx),
                stop_flag,
                task,
                wecom_handle: None,
                qq_tokens: None,
                feishu_tokens: None,
            });
        }

        tokio::time::timeout(Duration::from_millis(400), stop_sessions(sessions))
            .await
            .expect("slow-stopping sessions did not stop concurrently");
        assert_eq!(stopped_count.load(Ordering::SeqCst), count);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn begin_stop_interrupts_slow_read_only_discovery_pass() {
        use std::sync::mpsc;

        struct BlockingScanStore {
            entered: Arc<std::sync::Barrier>,
            release_rx: std::sync::Mutex<Option<mpsc::Receiver<()>>>,
        }

        impl crate::routes::ApiStoragePort for BlockingScanStore {
            fn query(
                &self,
                operation: &str,
                _payload: &Map<String, Value>,
            ) -> Result<Value, RouteStorageError> {
                if operation == "record.list" {
                    if let Some(rx) = self.release_rx.lock().unwrap().take() {
                        self.entered.wait();
                        let _ = rx.recv_timeout(Duration::from_secs(5));
                    }
                }
                Ok(Value::Array(Vec::new()))
            }

            fn command(
                &self,
                _operation: &str,
                _payload: &Map<String, Value>,
                _command_id: Option<&str>,
            ) -> Result<Value, RouteStorageError> {
                Ok(json!({ "ok": true }))
            }
        }

        struct Release(Option<mpsc::Sender<()>>);
        impl Drop for Release {
            fn drop(&mut self) {
                if let Some(tx) = self.0.take() {
                    let _ = tx.send(());
                }
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let entered = Arc::new(std::sync::Barrier::new(2));
        let (tx, rx) = mpsc::channel();
        let _release = Release(Some(tx));
        let store = Arc::new(BlockingScanStore {
            entered: Arc::clone(&entered),
            release_rx: std::sync::Mutex::new(Some(rx)),
        });
        let routes = NativeRoutes::with_store(store).with_data_dir(tmp.path());
        let handle = start(routes);

        let entered_bg = Arc::clone(&entered);
        tokio::task::spawn_blocking(move || {
            entered_bg.wait();
        })
        .await
        .unwrap();

        handle.begin_stop();
        tokio::time::timeout(Duration::from_millis(300), handle.stop())
            .await
            .expect("stop should interrupt read-only startup discovery promptly");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn supervisor_defers_startup_discovery_until_storage_ready() {
        struct CountingScanStore {
            scans: Arc<std::sync::atomic::AtomicUsize>,
        }

        impl crate::routes::ApiStoragePort for CountingScanStore {
            fn query(
                &self,
                operation: &str,
                _payload: &Map<String, Value>,
            ) -> Result<Value, RouteStorageError> {
                if operation == "record.list" {
                    self.scans.fetch_add(1, Ordering::SeqCst);
                }
                Ok(Value::Array(Vec::new()))
            }

            fn command(
                &self,
                _operation: &str,
                _payload: &Map<String, Value>,
                _command_id: Option<&str>,
            ) -> Result<Value, RouteStorageError> {
                Ok(json!({ "ok": true }))
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let scans = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let store = Arc::new(CountingScanStore {
            scans: Arc::clone(&scans),
        });
        let routes = NativeRoutes::with_store(store)
            .with_data_dir(tmp.path())
            .with_storage_readiness_gate();
        let handle = start(Arc::clone(&routes));

        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(
            scans.load(Ordering::SeqCst),
            0,
            "channel discovery must wait for the storage readiness gate"
        );

        routes.mark_storage_ready();
        tokio::time::timeout(Duration::from_secs(2), async {
            while scans.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("channel discovery runs after the storage gate opens");
        handle.stop().await;
    }
}
