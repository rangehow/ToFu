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
use tokio::task::JoinHandle;

use tofu_channels_router::channels::{model, outbox, platforms, registry};

use crate::routes::{now_millis, now_seconds, NativeRoutes};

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

/// Handle to the running channel supervisor, supporting graceful shutdown.
pub struct ChannelSupervisorHandle {
    stopped: Arc<AtomicBool>,
    stop_notify: Arc<Notify>,
    task: Mutex<Option<JoinHandle<()>>>,
}

impl ChannelSupervisorHandle {
    /// Request graceful stop of the supervisor and every hosted channel
    /// session, then wait for all tasks to exit.
    pub async fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        self.stop_notify.notify_waiters();
        let handle = self.task.lock().await.take();
        if let Some(handle) = handle {
            let _ = handle.await;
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
    async fn stop_and_join(mut self) {
        self.stop_flag.store(true, Ordering::Release);
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
        let _ = tokio::time::timeout(Duration::from_secs(3), &mut self.task).await;
        if !self.task.is_finished() {
            self.task.abort();
            let _ = self.task.await;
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

async fn discover_accounts(routes: &NativeRoutes) -> Vec<DiscoveredAccount> {
    // List keys with `include_value: false` first so channel events, threads,
    // outbox records, and audit entries are never deserialized during account
    // discovery; fetch full values ONLY for matching `u{owner}/account/{ch}` keys.
    let Ok(keys) = store_scan_keys_with(&routes.store, "u").await else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for key in keys {
        let Some((owner, channel)) = parse_account_key(&key) else {
            continue;
        };
        let Ok((Some(record), _)) = store_get_with(&routes.store, &key).await else {
            continue;
        };
        out.push(DiscoveredAccount {
            owner,
            channel,
            record,
        });
    }
    out
}

fn account_is_terminal_stopped(account: &Map<String, Value>) -> bool {
    let state = account
        .get("status")
        .and_then(|s| s.get("state"))
        .and_then(Value::as_str)
        .unwrap_or("");
    matches!(state, "needs_login" | "kicked")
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
    let config_wake = routes.channel_supervisor_wake();
    let outbox_wake = routes.channel_outbox_wake();
    let mut sessions: HashMap<(i64, String), ActiveSession> = HashMap::new();
    let mut qq_token_caches: HashMap<i64, qq_bridge::QQTokenCache> = HashMap::new();
    let mut feishu_token_caches: HashMap<i64, feishu_bridge::FeishuTokenCache> = HashMap::new();

    let mut reconcile_interval = tokio::time::interval(RECONCILE_TICK);
    reconcile_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut outbox_interval = tokio::time::interval(OUTBOX_WATCH_TICK);
    outbox_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    // Immediate startup pass.
    let mut current_accounts = discover_accounts(&routes).await;
    reconcile_sessions(
        &routes,
        &overrides,
        &current_accounts,
        &mut sessions,
        &mut qq_token_caches,
        &mut feishu_token_caches,
    )
    .await;
    let mut next_retry_at_ms = drain_all_owners(
        &routes,
        &overrides,
        &current_accounts,
        &mut sessions,
        &mut qq_token_caches,
        &mut feishu_token_caches,
    )
    .await;

    loop {
        if stopped.load(Ordering::Acquire) {
            break;
        }
        let has_enabled = has_enabled_accounts(&sessions, &current_accounts);

        enum Trigger {
            Stop,
            Reconcile,
            Outbox,
        }

        let trigger = tokio::select! {
            biased;
            _ = stop_notify.notified() => Trigger::Stop,
            _ = config_wake.notified() => Trigger::Reconcile,
            _ = outbox_wake.notified() => Trigger::Outbox,
            _ = wait_until(next_retry_at_ms) => Trigger::Outbox,
            _ = reconcile_interval.tick() => Trigger::Reconcile,
            _ = outbox_interval.tick(), if has_enabled => Trigger::Outbox,
        };

        if stopped.load(Ordering::Acquire) || matches!(trigger, Trigger::Stop) {
            break;
        }

        match trigger {
            Trigger::Reconcile => {
                current_accounts = discover_accounts(&routes).await;
                reconcile_sessions(
                    &routes,
                    &overrides,
                    &current_accounts,
                    &mut sessions,
                    &mut qq_token_caches,
                    &mut feishu_token_caches,
                )
                .await;
                next_retry_at_ms = drain_all_owners(
                    &routes,
                    &overrides,
                    &current_accounts,
                    &mut sessions,
                    &mut qq_token_caches,
                    &mut feishu_token_caches,
                )
                .await;
            }
            Trigger::Outbox => {
                // Reuse live `current_accounts` on periodic outbox ticks when an
                // account is already known to be enabled; if an outbox wake arrives
                // while `has_enabled` is still false (e.g., an account was enabled
                // after startup and outbox woke before reconcile ran), refresh
                // `current_accounts` immediately so delivery is never delayed.
                let reaped = reap_finished_sessions(&mut sessions).await;
                if !has_enabled {
                    current_accounts = discover_accounts(&routes).await;
                    reconcile_sessions(
                        &routes,
                        &overrides,
                        &current_accounts,
                        &mut sessions,
                        &mut qq_token_caches,
                        &mut feishu_token_caches,
                    )
                    .await;
                } else if reaped > 0 {
                    reconcile_sessions(
                        &routes,
                        &overrides,
                        &current_accounts,
                        &mut sessions,
                        &mut qq_token_caches,
                        &mut feishu_token_caches,
                    )
                    .await;
                }
                next_retry_at_ms = drain_all_owners(
                    &routes,
                    &overrides,
                    &current_accounts,
                    &mut sessions,
                    &mut qq_token_caches,
                    &mut feishu_token_caches,
                )
                .await;
            }
            Trigger::Stop => break,
        }
    }

    // Graceful shutdown: stop and join all active channel sessions cleanly.
    for (_, session) in sessions.drain() {
        session.stop_and_join().await;
    }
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

async fn reap_finished_sessions(sessions: &mut HashMap<(i64, String), ActiveSession>) -> usize {
    let finished_keys: Vec<(i64, String)> = sessions
        .iter()
        .filter(|&(_k, s)| s.task.is_finished())
        .map(|(k, _s)| k.clone())
        .collect();
    let count = finished_keys.len();
    for key in finished_keys {
        if let Some(session) = sessions.remove(&key) {
            let _ = session.task.await;
        }
    }
    count
}

async fn reconcile_sessions(
    routes: &Arc<NativeRoutes>,
    overrides: &SupervisorOverrides,
    accounts: &[DiscoveredAccount],
    sessions: &mut HashMap<(i64, String), ActiveSession>,
    qq_token_caches: &mut HashMap<i64, qq_bridge::QQTokenCache>,
    feishu_token_caches: &mut HashMap<i64, feishu_bridge::FeishuTokenCache>,
) {
    reap_finished_sessions(sessions).await;

    let mut desired: BTreeMap<(i64, String), &Map<String, Value>> = BTreeMap::new();
    for acc in accounts {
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
    for key in to_stop {
        if let Some(session) = sessions.remove(&key) {
            session.stop_and_join().await;
        }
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

async fn drain_all_owners(
    routes: &Arc<NativeRoutes>,
    overrides: &SupervisorOverrides,
    accounts: &[DiscoveredAccount],
    sessions: &mut HashMap<(i64, String), ActiveSession>,
    qq_token_caches: &mut HashMap<i64, qq_bridge::QQTokenCache>,
    feishu_token_caches: &mut HashMap<i64, feishu_bridge::FeishuTokenCache>,
) -> Option<i64> {
    let mut earliest_retry: Option<i64> = None;
    let mut github_owners = HashSet::new();

    for acc in accounts {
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
        let retry = drain_outbox_for_channel(
            routes,
            overrides,
            acc.owner,
            &acc.channel,
            &acc.record,
            sessions,
            qq_token_caches,
            feishu_token_caches,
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
async fn drain_outbox_for_channel(
    routes: &NativeRoutes,
    overrides: &SupervisorOverrides,
    owner: i64,
    channel: &str,
    account: &Map<String, Value>,
    sessions: &mut HashMap<(i64, String), ActiveSession>,
    qq_token_caches: &mut HashMap<i64, qq_bridge::QQTokenCache>,
    feishu_token_caches: &mut HashMap<i64, feishu_bridge::FeishuTokenCache>,
) -> Option<i64> {
    let prefix = format!("u{owner}/outbox-active/{channel}:");
    let Ok(index_rows) = store_scan_with(&routes.store, &prefix).await else {
        return None;
    };
    if index_rows.is_empty() {
        return None;
    }

    let mut loaded: Vec<(String, Map<String, Value>, i64, String, i64)> = Vec::new();
    for idx_row in index_rows {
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
        let Ok((Some(item), item_ver)) = store_get_with(&routes.store, &outbox_key).await else {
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
        for pos in group {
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
                let claimed = match outbox::transition_claim(&Value::Object(item.clone()), now, None)
                {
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
                    let attempt_at_ms = item
                        .get("attemptAtMs")
                        .and_then(Value::as_i64)
                        .unwrap_or(0);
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
                            let _ = remove_outbox_active_index(
                                &routes.store,
                                &index_key,
                                index_ver,
                            )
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
                            let _ = remove_outbox_active_index(
                                &routes.store,
                                &index_key,
                                index_ver,
                            )
                            .await;
                        }
                    }
                }
                SendOutcome::Deferred {
                    code,
                    retry_after_ms,
                    detail: _,
                } => {
                    if let Ok(Some(mut next)) = outbox::transition_defer(
                        &Value::Object(item.clone()),
                        &code,
                        now_millis(),
                        retry_after_ms,
                    ) {
                        next.insert("updatedAtMs".to_owned(), json!(now_millis()));
                        if let Some(at) = next.get("notBeforeMs").and_then(Value::as_i64) {
                            earliest_retry =
                                Some(earliest_retry.map_or(at, |prev| prev.min(at)));
                        }
                        let _ =
                            store_put_with(&routes.store, &outbox_key, next, item_ver).await;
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
                    if let Ok(Some(mut next)) = outbox::transition_defer(
                        &Value::Object(item.clone()),
                        "not_connected",
                        now_millis(),
                        None,
                    ) {
                        next.insert("updatedAtMs".to_owned(), json!(now_millis()));
                        let _ =
                            store_put_with(&routes.store, &outbox_key, next, item_ver).await;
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
                        let _ =
                            store_put_with(&routes.store, &outbox_key, next, item_ver).await;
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
            Some(handle) => handle.send_markdown_with_marker(kind, peer, text, marker).await,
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
}
