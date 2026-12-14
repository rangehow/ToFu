//! Process-local notifications for waiting on native background command snapshots.
//! The command registry and durable receipt queue remain the read authorities.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::Value;
use tofu_storage_client::{Cancellation, StorageV2Client};

use crate::engine::cancel::{CancelGuard, CancelToken};
use crate::engine::resident::{now_unix_ms, BackgroundCommandScope};

#[derive(Default)]
pub(in crate::engine) struct BackgroundPollEvents {
    listeners: Mutex<Vec<Weak<Listener>>>,
}

struct Listener {
    owner: u64,
    conversation: String,
    scope: BackgroundCommandScope,
    task: String,
    changed: Mutex<BTreeSet<String>>,
    swarms: Mutex<BTreeSet<(String, String)>>,
    wake: mpsc::SyncSender<()>,
}

pub(in crate::engine) struct BackgroundPollSubscription {
    listener: Arc<Listener>,
    receiver: mpsc::Receiver<()>,
}

impl BackgroundPollEvents {
    pub(in crate::engine) fn subscribe(
        &self,
        owner: u64,
        conversation: &str,
        scope: BackgroundCommandScope,
        task: &str,
    ) -> BackgroundPollSubscription {
        // A single slot coalesces wakeups. The set retains the identities that
        // changed while the waiter was reading the existing authorities.
        let (wake, receiver) = mpsc::sync_channel(1);
        let listener = Arc::new(Listener {
            owner,
            conversation: conversation.to_owned(),
            scope,
            task: task.to_owned(),
            changed: Mutex::new(BTreeSet::new()),
            swarms: Mutex::new(BTreeSet::new()),
            wake,
        });
        let mut listeners = self
            .listeners
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        listeners.retain(|listener| listener.strong_count() != 0);
        listeners.push(Arc::downgrade(&listener));
        BackgroundPollSubscription { listener, receiver }
    }

    fn notify(&self, matches: impl Fn(&Listener) -> bool, command: Option<&str>) {
        let mut listeners = self
            .listeners
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        listeners.retain(|listener| {
            let Some(listener) = listener.upgrade() else {
                return false;
            };
            if matches(&listener) {
                if let Some(command) = command {
                    listener
                        .changed
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .insert(command.to_owned());
                }
                let _ = listener.wake.try_send(());
            }
            true
        });
    }

    pub(in crate::engine) fn notify_all(&self) {
        self.notify(|_| true, None);
    }

    pub(in crate::engine) fn command_settled(
        &self,
        owner: u64,
        conversation: &str,
        scope: BackgroundCommandScope,
        command: &str,
    ) {
        self.notify(
            |listener| {
                listener.owner == owner
                    && listener.conversation == conversation
                    && listener.scope == scope
            },
            Some(command),
        );
    }

    pub(in crate::engine) fn swarm_changed(
        &self,
        owner: u64,
        conversation: &str,
        scope: BackgroundCommandScope,
        swarm_key: &str,
        run: &str,
    ) {
        self.notify(
            |listener| {
                listener.owner == owner
                    && listener.conversation == conversation
                    && listener.scope == scope
                    && listener
                        .swarms
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .iter()
                        .any(|(key, bound)| key == swarm_key && bound == run)
            },
            None,
        );
    }

    pub(in crate::engine) fn steer_queued(&self, owner: u64, task: &str) {
        self.notify(
            |listener| listener.owner == owner && listener.task == task,
            None,
        );
    }
}

impl BackgroundPollSubscription {
    pub(super) fn bind_swarm(&self, key: &str, run: &str) {
        self.listener
            .swarms
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert((key.to_owned(), run.to_owned()));
    }

    pub(super) fn cancel_waker(&self) -> impl FnOnce() + Send + 'static {
        let wake = self.listener.wake.clone();
        move || {
            let _ = wake.try_send(());
        }
    }

    pub(super) fn wait(&self, remaining: Duration) {
        let _ = self.receiver.recv_timeout(remaining);
    }

    pub(super) fn take_changed(&self) -> BTreeSet<String> {
        std::mem::take(
            &mut *self
                .listener
                .changed
                .lock()
                .unwrap_or_else(|error| error.into_inner()),
        )
    }
}

/// Bridges committed changes of one owned run into the local Poll wake slot.
/// Poll rereads the authoritative roster after a notification or cursor gap.
pub(super) struct DurableSwarmWatch {
    token: Arc<Cancellation>,
    _cancel_guard: CancelGuard,
    worker: Option<JoinHandle<()>>,
    failed: Arc<AtomicBool>,
}

impl DurableSwarmWatch {
    pub(super) fn attach(
        storage: Arc<StorageV2Client>,
        conversation: &str,
        run: &str,
        deadline: Instant,
        cancel: &CancelToken,
        waiter: &BackgroundPollSubscription,
    ) -> Option<Self> {
        let token = Arc::new(Cancellation::new());
        let cancel_token = Arc::clone(&token);
        let cancel_guard = cancel.on_cancel(move || cancel_token.cancel());
        let observe = move |token: &Cancellation,
                            storage: &StorageV2Client,
                            conversation: &str,
                            run: &str,
                            cursor: Value,
                            budget: u64| {
            let remaining = deadline
                .saturating_duration_since(Instant::now())
                .as_millis() as u64;
            storage.swarm_result_watch(
                conversation,
                run,
                cursor,
                now_unix_ms().saturating_add(remaining.min(budget)),
                token,
            )
        };
        let first = observe(
            &token,
            &storage,
            conversation,
            run,
            Value::Null,
            crate::engine::serve::ACTION_WAIT_MS,
        )
        .ok()?;
        let (conversation, run) = (conversation.to_owned(), run.to_owned());
        let failed = Arc::new(AtomicBool::new(false));
        let watch_failed = Arc::clone(&failed);
        let watch_token = Arc::clone(&token);
        let wake = waiter.listener.wake.clone();
        let worker =
            std::thread::Builder::new()
                .name("tofu-swarm-poll-watch".into())
                .spawn(move || {
                    let mut cursor = first["cursor"].clone();
                    while !watch_token.is_cancelled() && Instant::now() < deadline {
                        let started_at = Instant::now();
                        let request_budget = deadline.saturating_duration_since(started_at).min(
                            Duration::from_millis(crate::engine::serve::HORIZON_REANCHOR_MS),
                        );
                        match observe(
                            &watch_token,
                            &storage,
                            &conversation,
                            &run,
                            cursor.clone(),
                            request_budget.as_millis() as u64,
                        ) {
                            Ok(reply) => {
                                cursor = reply["cursor"].clone();
                                if reply["results"]
                                    .as_array()
                                    .is_none_or(|results| !results.is_empty())
                                {
                                    let _ = wake.try_send(());
                                }
                            }
                            Err(error)
                                if error.code == "database_timeout"
                                    && started_at.elapsed() >= request_budget => {}
                            Err(_) => {
                                if !watch_token.is_cancelled() {
                                    watch_failed.store(true, Ordering::Release);
                                    let _ = wake.try_send(());
                                }
                                break;
                            }
                        }
                    }
                })
                .ok()?;
        Some(Self {
            token,
            _cancel_guard: cancel_guard,
            worker: Some(worker),
            failed,
        })
    }

    pub(super) fn failed(&self) -> bool {
        self.failed.load(Ordering::Acquire)
    }
}

impl Drop for DurableSwarmWatch {
    fn drop(&mut self) {
        self.token.cancel();
        let _ = self.worker.take().expect("admitted Swarm watch").join();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tofu_storage_client::{ClientConfig, StorageV2Client};

    fn scope(tenant: u64) -> BackgroundCommandScope {
        let client = StorageV2Client::new(ClientConfig::new(
            "127.0.0.1",
            1,
            &[0x42; 32],
            1,
            Some(tenant),
        ))
        .unwrap();
        BackgroundCommandScope::from_storage(&client).unwrap()
    }

    #[test]
    fn swarm_event_requires_exact_run_and_is_buffered_before_the_waiter_sleeps() {
        let events = BackgroundPollEvents::default();
        let owned = scope(12);
        let waiter = events.subscribe(1, "conversation", owned, "task");
        events.swarm_changed(1, "conversation", owned, "swarm", "run");
        assert_eq!(waiter.receiver.try_recv(), Err(mpsc::TryRecvError::Empty));

        waiter.bind_swarm("swarm", "run");
        events.swarm_changed(2, "conversation", owned, "swarm", "run");
        events.swarm_changed(1, "another-conversation", owned, "swarm", "run");
        events.swarm_changed(1, "conversation", scope(13), "swarm", "run");
        events.swarm_changed(1, "conversation", owned, "another-swarm", "run");
        events.swarm_changed(1, "conversation", owned, "swarm", "old-run");
        assert_eq!(waiter.receiver.try_recv(), Err(mpsc::TryRecvError::Empty));

        // Terminal publication can precede the receiver's first blocking call.
        events.swarm_changed(1, "conversation", owned, "swarm", "run");
        events.swarm_changed(1, "conversation", owned, "swarm", "run");
        assert_eq!(waiter.receiver.try_recv(), Ok(()));
        assert_eq!(waiter.receiver.try_recv(), Err(mpsc::TryRecvError::Empty));
    }

    #[test]
    fn notify_all_wakes_every_active_waiter_immediately_on_quiesce() {
        let events = BackgroundPollEvents::default();
        let owned = scope(42);
        let w1 = events.subscribe(1, "lead-1", owned, "task-1");
        let w2 = events.subscribe(1, "lead-2", owned, "task-2");
        assert_eq!(w1.receiver.try_recv(), Err(mpsc::TryRecvError::Empty));
        assert_eq!(w2.receiver.try_recv(), Err(mpsc::TryRecvError::Empty));

        events.notify_all();
        assert_eq!(w1.receiver.try_recv(), Ok(()));
        assert_eq!(w2.receiver.try_recv(), Ok(()));
    }
}
