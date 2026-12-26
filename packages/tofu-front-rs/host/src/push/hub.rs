//! Subscription routing: port of `PushHub` (`packages/tofu-core-rs/src`).
//!
//! `(channel, taskId)` subscriptions select local sockets, `taskId = "*"`
//! subscribes to every task of a channel, and the frame owner narrows
//! delivery to that owner's sockets. Empty buckets are pruned so the
//! registry does not grow with every task ever viewed.
//!
//! The hub also reports *mirror* transitions: the first socket of an owner
//! subscribing to `(channel, taskId)` and the last one leaving. The bridge
//! sends them to Python so `PushHub.has_subscriber` (demand-driven producers)
//! and the cross-replica subscription lease keep working while the sockets
//! live here.
//!
//! A hub generation fences registration against a bridge that died between
//! admission and registration (`reset`).

use crate::push::client::{PushClient, Stream};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use tokio::sync::mpsc;

pub type SocketId = u64;
pub type ObserverId = u64;

/// Structured event delivered to non-WebSocket hub observers (such as the
/// outbound signed webhook dispatcher).
#[derive(Clone, Debug)]
pub struct PushEventEnvelope {
    pub channel: String,
    pub task_id: String,
    pub owner_user_id: String,
    pub payload: Arc<str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MirrorChange {
    Subscribed {
        channel: String,
        task_id: String,
        user_id: String,
    },
    Unsubscribed {
        channel: String,
        task_id: String,
        user_id: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegisterRefusal {
    /// The hub is closing for shutdown (Python's `register` fence: 503).
    Draining,
    /// The bridge generation that admitted the socket is gone.
    StaleGeneration,
}

#[derive(Default)]
struct OwnerPushState {
    sockets: HashMap<SocketId, Arc<PushClient>>,
    // Nested channel -> task_id -> socket_ids strictly scoped to this owner,
    // so `deliver` and `has_subscriber` use borrowed lookups and never scan
    // foreign owners' wildcard subscriptions. Bucket non-emptiness also gives
    // exact mirror first/last subscriber transitions with no separate mirror map.
    subscriptions: HashMap<String, HashMap<String, HashSet<SocketId>>>,
    // Reverse index socket -> (channel -> tasks), kept in lockstep with
    // `subscriptions` so `unregister` touches only the disconnecting socket's
    // own subscriptions.
    socket_subs: HashMap<SocketId, HashMap<String, HashSet<String>>>,
}

#[derive(Default)]
struct HubMeta {
    draining: bool,
    generation: u64,
    next_socket: SocketId,
    // SocketId -> owner_user_id for O(1) shard routing on socket operations.
    socket_owners: HashMap<SocketId, String>,
}

enum ObserverSender {
    Unbounded(mpsc::UnboundedSender<PushEventEnvelope>),
    Bounded(mpsc::Sender<PushEventEnvelope>),
}

impl ObserverSender {
    fn is_closed(&self) -> bool {
        match self {
            Self::Unbounded(tx) => tx.is_closed(),
            Self::Bounded(tx) => tx.is_closed(),
        }
    }
}

struct ObserverEntry {
    id: ObserverId,
    enabled: bool,
    sender: ObserverSender,
}

#[derive(Default)]
struct ObserversState {
    next_id: ObserverId,
    entries: Vec<ObserverEntry>,
}

/// Owner-partitioned subscription router.
///
/// Lock order is strictly `meta -> owners -> owner_shard` (never reversed),
/// `observers` is an independent leaf lock (never nested with `meta` or
/// `owners`), and the hot `deliver` / `has_subscriber` paths never touch
/// `meta` and hold only a shared read guard on `owners` long enough to clone
/// the single target owner's shard `Arc`.
#[derive(Default)]
pub struct PushHub {
    draining: AtomicBool,
    generation: AtomicU64,
    active_observers: AtomicUsize,
    observer_dropped: AtomicU64,
    client_count: AtomicUsize,
    meta: Mutex<HubMeta>,
    owners: RwLock<HashMap<String, Arc<Mutex<OwnerPushState>>>>,
    observers: Mutex<ObserversState>,
}

enum DeliveryTargets {
    None,
    One(Arc<PushClient>),
    Many(Vec<Arc<PushClient>>),
}

impl PushHub {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register an initially-enabled observer channel that receives every
    /// non-draining published frame even when zero WebSocket clients are
    /// currently attached.
    pub fn register_observer(&self, tx: mpsc::UnboundedSender<PushEventEnvelope>) -> ObserverId {
        self.register_observer_inner(ObserverSender::Unbounded(tx), true)
    }

    /// Register a bounded observer channel with an explicit initial activation
    /// state. While disabled, the observer does not count toward
    /// [`Self::has_observers`] and does not trigger [`Self::deliver_lazy`]
    /// frame serialization. When full, published frames are dropped without
    /// blocking and counted in [`Self::observer_dropped_count`].
    pub fn register_bounded_observer(
        &self,
        tx: mpsc::Sender<PushEventEnvelope>,
        enabled: bool,
    ) -> ObserverId {
        self.register_observer_inner(ObserverSender::Bounded(tx), enabled)
    }

    fn register_observer_inner(&self, sender: ObserverSender, enabled: bool) -> ObserverId {
        let mut state = self
            .observers
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        state.next_id = state.next_id.wrapping_add(1).max(1);
        let id = state.next_id;
        if self.draining.load(Ordering::Acquire) || sender.is_closed() {
            // Drop `sender` immediately when draining or already closed so the
            // receiver observes closure and never leaks an observer slot.
            return id;
        }
        state.entries.push(ObserverEntry {
            id,
            enabled,
            sender,
        });
        let active = state.entries.iter().filter(|e| e.enabled).count();
        self.active_observers.store(active, Ordering::Release);
        id
    }

    /// Enable or disable a registered observer by ID. Returns `true` if the
    /// observer is still registered and live, or `false` if unknown/closed.
    pub fn set_observer_enabled(&self, id: ObserverId, enabled: bool) -> bool {
        let mut state = self
            .observers
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let mut found_live = false;
        state.entries.retain_mut(|entry| {
            if entry.sender.is_closed() {
                return false;
            }
            if entry.id == id {
                entry.enabled = enabled;
                found_live = true;
            }
            true
        });
        let active = state.entries.iter().filter(|e| e.enabled).count();
        self.active_observers.store(active, Ordering::Release);
        found_live
    }

    /// Remove a registered observer by ID and refresh the active-observer count.
    pub fn unregister_observer(&self, id: ObserverId) -> bool {
        let mut state = self
            .observers
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let before = state.entries.len();
        state.entries.retain(|entry| entry.id != id);
        let removed = state.entries.len() != before;
        let active = state.entries.iter().filter(|e| e.enabled).count();
        self.active_observers.store(active, Ordering::Release);
        removed
    }

    /// Total frames dropped because a bounded observer queue was full.
    pub fn observer_dropped_count(&self) -> u64 {
        self.observer_dropped.load(Ordering::Acquire)
    }

    /// Whether at least one live, enabled observer (e.g. outbound webhook
    /// dispatcher with active subscriptions) is listening on this hub.
    pub fn has_observers(&self) -> bool {
        self.active_observers.load(Ordering::Acquire) > 0
    }

    fn notify_observers(&self, channel: &str, task_id: &str, owner: &str, text: &Arc<str>) {
        if self.active_observers.load(Ordering::Acquire) == 0 {
            return;
        }
        let full_notice: Option<(ObserverId, usize, u64)>;
        {
            let mut state = self
                .observers
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            let mut remaining = state.entries.iter().filter(|e| e.enabled).count();
            if remaining == 0 {
                state.entries.retain(|entry| !entry.sender.is_closed());
                self.active_observers.store(0, Ordering::Release);
                return;
            }
            let mut env = Some(PushEventEnvelope {
                channel: channel.to_owned(),
                task_id: task_id.to_owned(),
                owner_user_id: owner.to_owned(),
                payload: Arc::clone(text),
            });
            let mut notice = None;
            state.entries.retain(|entry| {
                if !entry.enabled {
                    return !entry.sender.is_closed();
                }
                let frame = if remaining == 1 {
                    env.take()
                } else {
                    env.clone()
                };
                remaining = remaining.saturating_sub(1);
                let Some(frame) = frame else {
                    return true;
                };
                match &entry.sender {
                    ObserverSender::Unbounded(tx) => tx.send(frame).is_ok(),
                    ObserverSender::Bounded(tx) => match tx.try_send(frame) {
                        Ok(()) => true,
                        Err(mpsc::error::TrySendError::Full(_)) => {
                            let dropped = self.observer_dropped.fetch_add(1, Ordering::AcqRel) + 1;
                            if notice.is_none() && (dropped == 1 || dropped.is_power_of_two()) {
                                notice = Some((entry.id, tx.max_capacity(), dropped));
                            }
                            true
                        }
                        Err(mpsc::error::TrySendError::Closed(_)) => false,
                    },
                }
            });
            let active = state.entries.iter().filter(|e| e.enabled).count();
            self.active_observers.store(active, Ordering::Release);
            full_notice = notice;
        }
        if let Some((observer_id, capacity, dropped_total)) = full_notice {
            eprintln!(
                "[Push] observer_queue_full observer_id={observer_id} capacity={capacity} dropped_total={dropped_total} channel={channel} task={task_id} owner={owner}"
            );
        }
    }

    fn meta(&self) -> std::sync::MutexGuard<'_, HubMeta> {
        self.meta
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    fn owner_shard(&self, owner: &str) -> Option<Arc<Mutex<OwnerPushState>>> {
        self.owners
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(owner)
            .cloned()
    }

    fn get_or_create_owner_shard(&self, owner: &str) -> Arc<Mutex<OwnerPushState>> {
        if let Some(shard) = self.owner_shard(owner) {
            return shard;
        }
        let mut owners = self
            .owners
            .write()
            .unwrap_or_else(|poison| poison.into_inner());
        Arc::clone(
            owners
                .entry(owner.to_owned())
                .or_insert_with(|| Arc::new(Mutex::new(OwnerPushState::default()))),
        )
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    pub fn is_draining(&self) -> bool {
        self.draining.load(Ordering::Acquire)
    }

    pub fn register(
        &self,
        client: Arc<PushClient>,
        generation: u64,
    ) -> Result<SocketId, RegisterRefusal> {
        let mut meta = self.meta();
        if meta.draining {
            return Err(RegisterRefusal::Draining);
        }
        if meta.generation != generation {
            return Err(RegisterRefusal::StaleGeneration);
        }
        meta.next_socket += 1;
        let id = meta.next_socket;
        let owner = client.user_id.clone();
        meta.socket_owners.insert(id, owner.clone());
        let shard = self.get_or_create_owner_shard(&owner);
        let mut state = shard.lock().unwrap_or_else(|poison| poison.into_inner());
        state.sockets.insert(id, client);
        self.client_count.fetch_add(1, Ordering::Release);
        Ok(id)
    }

    pub fn client(&self, id: SocketId) -> Option<Arc<PushClient>> {
        let owner = self.meta().socket_owners.get(&id).cloned()?;
        let shard = self.owner_shard(&owner)?;
        let state = shard.lock().unwrap_or_else(|poison| poison.into_inner());
        state.sockets.get(&id).cloned()
    }

    pub fn client_count(&self) -> usize {
        self.client_count.load(Ordering::Acquire)
    }

    /// Register a local subscription without allocating Python-bridge mirror
    /// change records.
    pub fn subscribe_local(&self, id: SocketId, channel: &str, task_id: &str) -> bool {
        let Some(owner) = self.meta().socket_owners.get(&id).cloned() else {
            return false;
        };
        let Some(shard) = self.owner_shard(&owner) else {
            return false;
        };
        let mut state = shard.lock().unwrap_or_else(|poison| poison.into_inner());
        if !state.sockets.contains_key(&id) {
            return false;
        }
        let bucket = state
            .subscriptions
            .entry(channel.to_owned())
            .or_default()
            .entry(task_id.to_owned())
            .or_default();
        if !bucket.insert(id) {
            return false;
        }
        state
            .socket_subs
            .entry(id)
            .or_default()
            .entry(channel.to_owned())
            .or_default()
            .insert(task_id.to_owned());
        true
    }

    /// Remove a local subscription without allocating Python-bridge mirror
    /// change records.
    pub fn unsubscribe_local(&self, id: SocketId, channel: &str, task_id: &str) -> bool {
        let Some(owner) = self.meta().socket_owners.get(&id).cloned() else {
            return false;
        };
        let Some(shard) = self.owner_shard(&owner) else {
            return false;
        };
        let mut state = shard.lock().unwrap_or_else(|poison| poison.into_inner());
        if !state.sockets.contains_key(&id) {
            return false;
        }
        let Some(channel_subs) = state.subscriptions.get_mut(channel) else {
            return false;
        };
        let Some(task_clients) = channel_subs.get_mut(task_id) else {
            return false;
        };
        if !task_clients.remove(&id) {
            return false;
        }
        if task_clients.is_empty() {
            channel_subs.remove(task_id);
            if channel_subs.is_empty() {
                state.subscriptions.remove(channel);
            }
        }
        if let Some(channels) = state.socket_subs.get_mut(&id) {
            if let Some(tasks) = channels.get_mut(channel) {
                tasks.remove(task_id);
                if tasks.is_empty() {
                    channels.remove(channel);
                }
            }
            if channels.is_empty() {
                state.socket_subs.remove(&id);
            }
        }
        true
    }

    /// Remove a socket and every subscription it held without allocating a
    /// `Vec<MirrorChange>`.
    pub fn unregister_local(&self, id: SocketId) {
        let mut meta = self.meta();
        let Some(owner) = meta.socket_owners.remove(&id) else {
            return;
        };
        self.client_count.fetch_sub(1, Ordering::Release);
        let Some(shard) = self.owner_shard(&owner) else {
            return;
        };
        let owner_empty = {
            let mut state = shard.lock().unwrap_or_else(|poison| poison.into_inner());
            if state.sockets.remove(&id).is_none() {
                return;
            }
            let held = state.socket_subs.remove(&id).unwrap_or_default();
            for (channel, tasks) in held {
                for task_id in tasks {
                    let prune_channel = {
                        let Some(channel_subs) = state.subscriptions.get_mut(&channel) else {
                            continue;
                        };
                        let Some(task_clients) = channel_subs.get_mut(&task_id) else {
                            continue;
                        };
                        task_clients.remove(&id);
                        if task_clients.is_empty() {
                            channel_subs.remove(&task_id);
                        }
                        channel_subs.is_empty()
                    };
                    if prune_channel {
                        state.subscriptions.remove(&channel);
                    }
                }
            }
            state.sockets.is_empty()
        };
        if owner_empty {
            let mut owners = self
                .owners
                .write()
                .unwrap_or_else(|poison| poison.into_inner());
            if owners.get(&owner).is_some_and(|current| {
                Arc::ptr_eq(current, &shard)
                    && current
                        .lock()
                        .unwrap_or_else(|poison| poison.into_inner())
                        .sockets
                        .is_empty()
            }) {
                owners.remove(&owner);
            }
        }
    }

    pub fn subscribe(&self, id: SocketId, channel: &str, task_id: &str) -> Option<MirrorChange> {
        let owner = self.meta().socket_owners.get(&id).cloned()?;
        let shard = self.owner_shard(&owner)?;
        let mut state = shard.lock().unwrap_or_else(|poison| poison.into_inner());
        if !state.sockets.contains_key(&id) {
            return None;
        }
        let bucket = state
            .subscriptions
            .entry(channel.to_owned())
            .or_default()
            .entry(task_id.to_owned())
            .or_default();
        if !bucket.insert(id) {
            return None;
        }
        let became_first = bucket.len() == 1;
        state
            .socket_subs
            .entry(id)
            .or_default()
            .entry(channel.to_owned())
            .or_default()
            .insert(task_id.to_owned());
        became_first.then(|| MirrorChange::Subscribed {
            channel: channel.to_owned(),
            task_id: task_id.to_owned(),
            user_id: owner,
        })
    }

    pub fn unsubscribe(&self, id: SocketId, channel: &str, task_id: &str) -> Option<MirrorChange> {
        let owner = self.meta().socket_owners.get(&id).cloned()?;
        let shard = self.owner_shard(&owner)?;
        let mut state = shard.lock().unwrap_or_else(|poison| poison.into_inner());
        if !state.sockets.contains_key(&id) {
            return None;
        }
        let channel_subs = state.subscriptions.get_mut(channel)?;
        let task_clients = channel_subs.get_mut(task_id)?;
        if !task_clients.remove(&id) {
            return None;
        }
        let became_empty = task_clients.is_empty();
        if became_empty {
            channel_subs.remove(task_id);
            if channel_subs.is_empty() {
                state.subscriptions.remove(channel);
            }
        }
        if let Some(channels) = state.socket_subs.get_mut(&id) {
            if let Some(tasks) = channels.get_mut(channel) {
                tasks.remove(task_id);
                if tasks.is_empty() {
                    channels.remove(channel);
                }
            }
            if channels.is_empty() {
                state.socket_subs.remove(&id);
            }
        }
        became_empty.then(|| MirrorChange::Unsubscribed {
            channel: channel.to_owned(),
            task_id: task_id.to_owned(),
            user_id: owner,
        })
    }

    /// Remove a socket and every subscription it held.
    pub fn unregister(&self, id: SocketId) -> Vec<MirrorChange> {
        let mut meta = self.meta();
        let Some(owner) = meta.socket_owners.remove(&id) else {
            return Vec::new();
        };
        self.client_count.fetch_sub(1, Ordering::Release);
        let Some(shard) = self.owner_shard(&owner) else {
            return Vec::new();
        };
        let (changes, owner_empty) = {
            let mut state = shard.lock().unwrap_or_else(|poison| poison.into_inner());
            if state.sockets.remove(&id).is_none() {
                return Vec::new();
            }
            let held = state.socket_subs.remove(&id).unwrap_or_default();
            let mut changes = Vec::new();
            for (channel, tasks) in held {
                for task_id in tasks {
                    let (became_empty, prune_channel) = {
                        let Some(channel_subs) = state.subscriptions.get_mut(&channel) else {
                            continue;
                        };
                        let Some(task_clients) = channel_subs.get_mut(&task_id) else {
                            continue;
                        };
                        if !task_clients.remove(&id) {
                            continue;
                        }
                        let empty = task_clients.is_empty();
                        if empty {
                            channel_subs.remove(&task_id);
                        }
                        (empty, channel_subs.is_empty())
                    };
                    if prune_channel {
                        state.subscriptions.remove(&channel);
                    }
                    if became_empty {
                        changes.push(MirrorChange::Unsubscribed {
                            channel: channel.clone(),
                            task_id,
                            user_id: owner.clone(),
                        });
                    }
                }
            }
            (changes, state.sockets.is_empty())
        };
        if owner_empty {
            let mut owners = self
                .owners
                .write()
                .unwrap_or_else(|poison| poison.into_inner());
            if owners.get(&owner).is_some_and(|current| {
                Arc::ptr_eq(current, &shard)
                    && current
                        .lock()
                        .unwrap_or_else(|poison| poison.into_inner())
                        .sockets
                        .is_empty()
            }) {
                owners.remove(&owner);
            }
        }
        changes
    }

    /// Deliver one published frame (already-encoded `text`) to this hub's
    /// subscribers of `(channel, taskId)` and `(channel, "*")` owned by
    /// `owner_user_id`. Returns the number of sockets reached.
    pub fn deliver(
        &self,
        channel: &str,
        task_id: &str,
        owner_user_id: &str,
        latest_value_key: Option<&str>,
        text: Arc<str>,
    ) -> usize {
        self.deliver_lazy(channel, task_id, owner_user_id, latest_value_key, || text)
    }

    /// Deliver one lazily-encoded frame to this hub's subscribers of
    /// `(channel, taskId)` and `(channel, "*")` owned by `owner_user_id`.
    /// `build_frame` is evaluated ONLY when at least one subscriber socket or
    /// registered hub observer matches, keeping unsubscribed deliveries
    /// allocation-free.
    pub fn deliver_lazy<F>(
        &self,
        channel: &str,
        task_id: &str,
        owner_user_id: &str,
        latest_value_key: Option<&str>,
        build_frame: F,
    ) -> usize
    where
        F: FnOnce() -> Arc<str>,
    {
        let owner = owner_user_id.trim();
        if owner.is_empty() {
            eprintln!("[Push] rejected ownerless frame channel={channel} task={task_id}");
            return 0;
        }
        if self.draining.load(Ordering::Acquire) {
            return 0;
        }
        let has_observers = self.has_observers();
        if !has_observers && self.client_count.load(Ordering::Acquire) == 0 {
            return 0;
        }
        let targets = match self.owner_shard(owner) {
            None => DeliveryTargets::None,
            Some(shard) => {
                let state = shard.lock().unwrap_or_else(|poison| poison.into_inner());
                let Some(channel_subs) = state.subscriptions.get(channel) else {
                    if !has_observers {
                        return 0;
                    }
                    drop(state);
                    let text = build_frame();
                    self.notify_observers(channel, task_id, owner, &text);
                    return 0;
                };
                let exact = channel_subs.get(task_id).filter(|set| !set.is_empty());
                let wild = if task_id == "*" {
                    None
                } else {
                    channel_subs.get("*").filter(|set| !set.is_empty())
                };
                match (exact, wild) {
                    (None, None) => DeliveryTargets::None,
                    (Some(set), None) | (None, Some(set)) => {
                        if set.len() == 1 {
                            match set.iter().next().and_then(|id| state.sockets.get(id)) {
                                Some(client) => DeliveryTargets::One(Arc::clone(client)),
                                None => DeliveryTargets::None,
                            }
                        } else {
                            let mut out = Vec::with_capacity(set.len());
                            for id in set {
                                if let Some(client) = state.sockets.get(id) {
                                    out.push(Arc::clone(client));
                                }
                            }
                            match out.len() {
                                0 => DeliveryTargets::None,
                                1 => match out.pop() {
                                    Some(client) => DeliveryTargets::One(client),
                                    None => DeliveryTargets::None,
                                },
                                _ => DeliveryTargets::Many(out),
                            }
                        }
                    }
                    (Some(exact_set), Some(wild_set)) => {
                        if exact_set.len() == 1 && wild_set.len() == 1 {
                            let Some(&a) = exact_set.iter().next() else {
                                return 0;
                            };
                            let Some(&b) = wild_set.iter().next() else {
                                return 0;
                            };
                            if a == b {
                                match state.sockets.get(&a) {
                                    Some(client) => DeliveryTargets::One(Arc::clone(client)),
                                    None => DeliveryTargets::None,
                                }
                            } else {
                                let mut out = Vec::with_capacity(2);
                                if let Some(c) = state.sockets.get(&a) {
                                    out.push(Arc::clone(c));
                                }
                                if let Some(c) = state.sockets.get(&b) {
                                    out.push(Arc::clone(c));
                                }
                                match out.len() {
                                    0 => DeliveryTargets::None,
                                    1 => match out.pop() {
                                        Some(client) => DeliveryTargets::One(client),
                                        None => DeliveryTargets::None,
                                    },
                                    _ => DeliveryTargets::Many(out),
                                }
                            }
                        } else {
                            let mut out = Vec::with_capacity(exact_set.len() + wild_set.len());
                            for id in exact_set {
                                if let Some(client) = state.sockets.get(id) {
                                    out.push(Arc::clone(client));
                                }
                            }
                            for id in wild_set {
                                if !exact_set.contains(id) {
                                    if let Some(client) = state.sockets.get(id) {
                                        out.push(Arc::clone(client));
                                    }
                                }
                            }
                            match out.len() {
                                0 => DeliveryTargets::None,
                                1 => match out.pop() {
                                    Some(client) => DeliveryTargets::One(client),
                                    None => DeliveryTargets::None,
                                },
                                _ => DeliveryTargets::Many(out),
                            }
                        }
                    }
                }
            }
        };
        if !has_observers && matches!(targets, DeliveryTargets::None) {
            return 0;
        }
        let text = build_frame();
        if has_observers {
            self.notify_observers(channel, task_id, owner, &text);
        }
        let deliver_one =
            |client: &PushClient, stream: &Stream, frame: Arc<str>| match latest_value_key {
                Some(key) if !key.is_empty() => client.enqueue_latest(stream, key, frame),
                _ => client.enqueue_prepared(frame, Some(stream)),
            };
        match targets {
            DeliveryTargets::None => 0,
            DeliveryTargets::One(client) => {
                let stream: Stream = (channel.to_owned(), task_id.to_owned());
                deliver_one(&client, &stream, text);
                1
            }
            DeliveryTargets::Many(clients) => {
                let stream: Stream = (channel.to_owned(), task_id.to_owned());
                for client in &clients {
                    deliver_one(client, &stream, Arc::clone(&text));
                }
                clients.len()
            }
        }
    }

    /// Shutdown fence (`close_clients_for_shutdown`): refuse new sockets and
    /// wake every live one so it closes with the server-release code.
    pub fn close_for_shutdown(&self) -> usize {
        let shards: Vec<Arc<Mutex<OwnerPushState>>> = {
            let mut meta = self.meta();
            meta.draining = true;
            self.draining.store(true, Ordering::Release);
            self.owners
                .read()
                .unwrap_or_else(|poison| poison.into_inner())
                .values()
                .cloned()
                .collect()
        };
        let mut clients = Vec::new();
        for shard in shards {
            let state = shard.lock().unwrap_or_else(|poison| poison.into_inner());
            clients.extend(state.sockets.values().cloned());
        }
        for client in &clients {
            client.disconnect();
        }
        {
            let mut observers = self
                .observers
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            observers.entries.clear();
            self.active_observers.store(0, Ordering::Release);
        }
        clients.len()
    }

    /// The bridge ended: every socket admitted through it is released (the
    /// browser reconnects and reconciles) and its registrations are dropped
    /// without mirror traffic.
    pub fn reset(&self) -> usize {
        let drained_shards: Vec<Arc<Mutex<OwnerPushState>>> = {
            let mut meta = self.meta();
            meta.generation += 1;
            self.generation.store(meta.generation, Ordering::Release);
            meta.socket_owners.clear();
            self.client_count.store(0, Ordering::Release);
            let mut owners = self
                .owners
                .write()
                .unwrap_or_else(|poison| poison.into_inner());
            owners.drain().map(|(_, shard)| shard).collect()
        };
        let mut clients = Vec::new();
        for shard in drained_shards {
            let mut state = shard.lock().unwrap_or_else(|poison| poison.into_inner());
            state.subscriptions.clear();
            state.socket_subs.clear();
            clients.extend(state.sockets.drain().map(|(_, client)| client));
        }
        for client in &clients {
            client.disconnect();
        }
        clients.len()
    }

    pub fn has_subscriber(&self, channel: &str, task_id: &str, owner: &str) -> bool {
        if self.draining.load(Ordering::Acquire) {
            return false;
        }
        let Some(shard) = self.owner_shard(owner) else {
            return false;
        };
        let state = shard.lock().unwrap_or_else(|poison| poison.into_inner());
        let Some(tasks) = state.subscriptions.get(channel) else {
            return false;
        };
        tasks.get(task_id).is_some_and(|s| !s.is_empty())
            || (task_id != "*" && tasks.get("*").is_some_and(|s| !s.is_empty()))
    }

    pub fn subscription_buckets(&self) -> usize {
        let shards: Vec<Arc<Mutex<OwnerPushState>>> = self
            .owners
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
            .values()
            .cloned()
            .collect();
        shards
            .into_iter()
            .map(|shard| {
                shard
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .subscriptions
                    .values()
                    .map(HashMap::len)
                    .sum::<usize>()
            })
            .sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::push::client::Outgoing;

    fn socket(hub: &PushHub, user: &str) -> (SocketId, Arc<PushClient>) {
        let client = Arc::new(PushClient::new(user.into(), String::new(), 64));
        let id = hub.register(Arc::clone(&client), hub.generation()).unwrap();
        (id, client)
    }

    fn drained(client: &PushClient) -> Vec<String> {
        std::iter::from_fn(|| match client.try_next() {
            Some(Outgoing::Text(text)) => Some(text.to_string()),
            _ => None,
        })
        .collect()
    }

    #[test]
    fn routes_by_task_wildcard_and_owner() {
        let hub = PushHub::new();
        let (a, client_a) = socket(&hub, "1");
        let (b, client_b) = socket(&hub, "1");
        let (c, client_c) = socket(&hub, "2");
        hub.subscribe(a, "chat", "t1");
        hub.subscribe(b, "chat", "*");
        hub.subscribe(c, "chat", "*");
        assert_eq!(hub.deliver("chat", "t1", "1", None, Arc::from("f1")), 2);
        assert_eq!(hub.deliver("chat", "t2", "1", None, Arc::from("f2")), 1);
        assert_eq!(hub.deliver("paper", "t1", "1", None, Arc::from("f3")), 0);
        assert_eq!(hub.deliver("chat", "t1", " ", None, Arc::from("f4")), 0);
        assert_eq!(drained(&client_a), ["f1"]);
        assert_eq!(drained(&client_b), ["f1", "f2"]);
        assert!(drained(&client_c).is_empty());
    }

    #[test]
    fn a_socket_subscribed_twice_receives_a_frame_once() {
        let hub = PushHub::new();
        let (a, client) = socket(&hub, "1");
        hub.subscribe(a, "notify", "*");
        hub.subscribe(a, "notify", "x");
        hub.deliver("notify", "x", "1", None, Arc::from("f"));
        assert_eq!(drained(&client), ["f"]);
    }

    #[test]
    fn mirror_reports_first_and_last_subscriber_per_owner() {
        let hub = PushHub::new();
        let (a, _) = socket(&hub, "1");
        let (b, _) = socket(&hub, "1");
        let sub = |channel: &str, task: &str| MirrorChange::Subscribed {
            channel: channel.into(),
            task_id: task.into(),
            user_id: "1".into(),
        };
        let unsub = |channel: &str, task: &str| MirrorChange::Unsubscribed {
            channel: channel.into(),
            task_id: task.into(),
            user_id: "1".into(),
        };
        assert_eq!(hub.subscribe(a, "notify", "*"), Some(sub("notify", "*")));
        assert_eq!(hub.subscribe(a, "notify", "*"), None);
        assert_eq!(hub.subscribe(b, "notify", "*"), None);
        assert_eq!(hub.unsubscribe(a, "notify", "*"), None);
        assert_eq!(hub.unsubscribe(a, "notify", "*"), None);
        assert_eq!(hub.unsubscribe(a, "unknown", "*"), None);
        hub.subscribe(b, "chat", "t");
        let mut released = hub.unregister(b);
        released.sort_by_key(|change| format!("{change:?}"));
        assert_eq!(released, [unsub("chat", "t"), unsub("notify", "*")]);
        assert_eq!(hub.subscription_buckets(), 0);
    }

    #[test]
    fn shutdown_refuses_registration_and_disconnects() {
        let hub = PushHub::new();
        let (_, client) = socket(&hub, "1");
        assert_eq!(hub.close_for_shutdown(), 1);
        assert!(!client.is_connected());
        let late = Arc::new(PushClient::new("1".into(), String::new(), 64));
        assert_eq!(
            hub.register(late, hub.generation()),
            Err(RegisterRefusal::Draining)
        );
    }

    #[test]
    fn reset_fences_sockets_admitted_by_a_dead_bridge() {
        let hub = PushHub::new();
        let admitted_under = hub.generation();
        let (a, client) = socket(&hub, "1");
        hub.subscribe(a, "notify", "*");
        assert_eq!(hub.reset(), 1);
        assert!(!client.is_connected());
        assert!(hub.unregister(a).is_empty());
        let late = Arc::new(PushClient::new("1".into(), String::new(), 64));
        assert_eq!(
            hub.register(late, admitted_under),
            Err(RegisterRefusal::StaleGeneration)
        );
    }

    #[test]
    fn latest_value_frames_coalesce_per_socket() {
        let hub = PushHub::new();
        let (a, client) = socket(&hub, "1");
        hub.subscribe(a, "office", "__office__");
        for value in ["v1", "v2", "v3"] {
            hub.deliver("office", "__office__", "1", Some("fact"), Arc::from(value));
        }
        assert_eq!(drained(&client), ["v3"]);
    }

    #[test]
    fn contracted_push_frames_route_on_their_declared_channel() {
        use serde_json::Value;
        use tofu_contracts::generated_events_v1::{push_frame_metadata, PUSH_FRAMES};
        let fixtures = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../contracts/fixtures/push");
        let hub = PushHub::new();
        let client = Arc::new(PushClient::new("7".into(), String::new(), 64));
        let id = hub.register(Arc::clone(&client), hub.generation()).unwrap();
        for metadata in PUSH_FRAMES {
            hub.subscribe(id, metadata.channel, "*");
        }
        let mut routed = 0;
        for entry in std::fs::read_dir(fixtures).unwrap() {
            let path = entry.unwrap().path();
            let text = std::fs::read_to_string(&path).unwrap();
            let fixture: Value = serde_json::from_str(&text).unwrap();
            let metadata =
                push_frame_metadata(fixture["type"].as_str().unwrap()).expect("contracted type");
            assert_eq!(
                hub.deliver(
                    metadata.channel,
                    metadata.task,
                    "7",
                    None,
                    Arc::from(text.as_str())
                ),
                1,
                "{}",
                path.display()
            );
            routed += 1;
        }
        assert_eq!(routed, PUSH_FRAMES.len());
    }

    #[test]
    fn owner_shards_prune_on_disconnect_and_isolate_concurrent_owners() {
        let hub = PushHub::new();
        let (a, ca) = socket(&hub, "owner-a");
        let (b, cb) = socket(&hub, "owner-b");
        hub.subscribe(a, "chat", "*");
        hub.subscribe(b, "chat", "*");
        assert!(hub.has_subscriber("chat", "t1", "owner-a"));
        assert!(hub.has_subscriber("chat", "t1", "owner-b"));
        assert!(!hub.has_subscriber("chat", "t1", "owner-c"));

        assert_eq!(
            hub.deliver("chat", "t1", "owner-a", None, Arc::from("for-a")),
            1
        );
        assert_eq!(drained(&ca), ["for-a"]);
        assert!(drained(&cb).is_empty());

        hub.unregister(a);
        assert!(!hub.has_subscriber("chat", "t1", "owner-a"));
        assert!(hub.has_subscriber("chat", "t1", "owner-b"));
        assert_eq!(hub.owners.read().unwrap().len(), 1);
        hub.unregister(b);
        assert_eq!(hub.owners.read().unwrap().len(), 0);
        assert_eq!(hub.subscription_buckets(), 0);
        assert_eq!(hub.client_count(), 0);
    }

    #[test]
    fn deliver_lazy_skips_frame_builder_when_unsubscribed_and_updates_atomic_client_count() {
        let hub = PushHub::new();
        assert_eq!(hub.client_count(), 0);

        let mut built = 0usize;
        assert_eq!(
            hub.deliver_lazy("chat", "t1", "1", None, || {
                built += 1;
                Arc::from("should-not-build")
            }),
            0
        );
        assert_eq!(built, 0);

        let (a, ca) = socket(&hub, "1");
        assert_eq!(hub.client_count(), 1);
        hub.subscribe(a, "chat", "t1");

        // Unsubscribed task under the same connected owner must NOT run builder.
        assert_eq!(
            hub.deliver_lazy("chat", "t2", "1", None, || {
                built += 1;
                Arc::from("unused")
            }),
            0
        );
        assert_eq!(built, 0);

        // Subscribed task evaluates builder exactly once.
        assert_eq!(
            hub.deliver_lazy("chat", "t1", "1", None, || {
                built += 1;
                Arc::from("delivered")
            }),
            1
        );
        assert_eq!(built, 1);
        assert_eq!(drained(&ca), ["delivered"]);

        // Registered observer triggers builder even with zero matching sockets.
        let (obs_tx, mut obs_rx) = mpsc::unbounded_channel();
        hub.register_observer(obs_tx);
        assert_eq!(
            hub.deliver_lazy("chat", "t-other", "2", None, || {
                built += 1;
                Arc::from("for-observer")
            }),
            0
        );
        assert_eq!(built, 2);
        let env = obs_rx.try_recv().expect("observer received frame");
        assert_eq!(&*env.payload, "for-observer");

        hub.unregister(a);
        assert_eq!(hub.client_count(), 0);
        let (b, _) = socket(&hub, "2");
        assert_eq!(hub.client_count(), 1);
        hub.reset();
        assert_eq!(hub.client_count(), 0);
        let _ = b;
    }

    #[test]
    fn bounded_observer_gates_deliver_lazy_and_drops_when_full_without_blocking() {
        let hub = PushHub::new();
        let (tx, mut rx) = mpsc::channel(2);
        let id = hub.register_bounded_observer(tx, false);
        assert!(!hub.has_observers());

        let mut built = 0usize;
        assert_eq!(
            hub.deliver_lazy("chat", "t1", "1", None, || {
                built += 1;
                Arc::from("skipped-while-disabled")
            }),
            0
        );
        assert_eq!(built, 0);
        assert!(rx.try_recv().is_err());

        assert!(hub.set_observer_enabled(id, true));
        assert!(hub.has_observers());
        for seq in 0..4 {
            assert_eq!(
                hub.deliver_lazy("chat", "t1", "1", None, || {
                    built += 1;
                    Arc::from(format!("frame-{seq}"))
                }),
                0
            );
        }
        assert_eq!(built, 4);
        assert_eq!(hub.observer_dropped_count(), 2);
        assert_eq!(&*rx.try_recv().expect("frame 0").payload, "frame-0");
        assert_eq!(&*rx.try_recv().expect("frame 1").payload, "frame-1");
        assert!(rx.try_recv().is_err());

        assert!(hub.set_observer_enabled(id, false));
        assert!(!hub.has_observers());
        hub.deliver_lazy("chat", "t1", "1", None, || {
            built += 1;
            Arc::from("skipped-after-disable")
        });
        assert_eq!(built, 4);

        // `reset` releases WebSocket sockets without tearing down observers.
        assert!(hub.set_observer_enabled(id, true));
        hub.reset();
        assert!(hub.has_observers());

        // `close_for_shutdown` clears observers and closes their channel senders.
        hub.close_for_shutdown();
        assert!(!hub.has_observers());
        assert_eq!(
            rx.try_recv().unwrap_err(),
            mpsc::error::TryRecvError::Disconnected
        );
    }

    #[test]
    fn active_observer_count_tracks_multiple_observers_independently() {
        let hub = PushHub::new();
        let (tx_a, _rx_a) = mpsc::channel(4);
        let (tx_b, _rx_b) = mpsc::channel(4);
        let id_a = hub.register_bounded_observer(tx_a, true);
        let id_b = hub.register_bounded_observer(tx_b, false);
        assert!(hub.has_observers());

        assert!(hub.set_observer_enabled(id_b, true));
        assert!(hub.set_observer_enabled(id_a, false));
        assert!(hub.has_observers());

        assert!(hub.set_observer_enabled(id_b, false));
        assert!(!hub.has_observers());

        assert!(hub.unregister_observer(id_a));
        assert!(!hub.unregister_observer(id_a));
    }
}
