//! Process-local notifications for waiting on native background command snapshots.
//! The command registry and durable receipt queue remain the read authorities.

use std::collections::BTreeSet;
use std::sync::{mpsc, Arc, Mutex, Weak};
use std::time::Duration;

use crate::engine::resident::BackgroundCommandScope;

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
    swarm: Mutex<Option<(String, String)>>,
    wake: mpsc::SyncSender<()>,
}

pub(in crate::engine) struct BackgroundPollSubscription {
    listener: Arc<Listener>,
    receiver: mpsc::Receiver<()>,
}

impl BackgroundPollEvents {
    pub(in crate::engine) fn subscribe(
        &self, owner: u64, conversation: &str, scope: BackgroundCommandScope, task: &str,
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
            swarm: Mutex::new(None),
            wake,
        });
        let mut listeners = self.listeners.lock().unwrap_or_else(|error| error.into_inner());
        listeners.retain(|listener| listener.strong_count() != 0);
        listeners.push(Arc::downgrade(&listener));
        BackgroundPollSubscription { listener, receiver }
    }

    fn notify(&self, matches: impl Fn(&Listener) -> bool, command: Option<&str>) {
        let mut listeners = self.listeners.lock().unwrap_or_else(|error| error.into_inner());
        listeners.retain(|listener| {
            let Some(listener) = listener.upgrade() else { return false };
            if matches(&listener) {
                if let Some(command) = command {
                    listener.changed.lock().unwrap_or_else(|error| error.into_inner())
                        .insert(command.to_owned());
                }
                let _ = listener.wake.try_send(());
            }
            true
        });
    }

    pub(in crate::engine) fn command_settled(
        &self, owner: u64, conversation: &str, scope: BackgroundCommandScope, command: &str,
    ) {
        self.notify(
            |listener| listener.owner == owner && listener.conversation == conversation
                && listener.scope == scope,
            Some(command),
        );
    }

    pub(in crate::engine) fn swarm_changed(
        &self, owner: u64, conversation: &str, scope: BackgroundCommandScope,
        swarm_key: &str, run: &str,
    ) {
        self.notify(|listener| {
            listener.owner == owner && listener.conversation == conversation && listener.scope == scope
                && listener.swarm.lock().unwrap_or_else(|error| error.into_inner()).as_ref()
                    .is_some_and(|(key, bound)| key == swarm_key && bound == run)
        }, None);
    }

    pub(in crate::engine) fn steer_queued(&self, owner: u64, task: &str) {
        self.notify(|listener| listener.owner == owner && listener.task == task, None);
    }
}

impl BackgroundPollSubscription {
    pub(super) fn bind_swarm(&self, key: &str, run: &str) {
        *self.listener.swarm.lock().unwrap_or_else(|error| error.into_inner()) =
            Some((key.to_owned(), run.to_owned()));
    }

    pub(super) fn cancel_waker(&self) -> impl FnOnce() + Send + 'static {
        let wake = self.listener.wake.clone();
        move || { let _ = wake.try_send(()); }
    }

    pub(super) fn wait(&self, remaining: Duration) {
        let _ = self.receiver.recv_timeout(remaining);
    }

    pub(super) fn take_changed(&self) -> BTreeSet<String> {
        std::mem::take(&mut *self.listener.changed.lock().unwrap_or_else(|error| error.into_inner()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tofu_storage_client::{ClientConfig, StorageV2Client};

    fn scope(tenant: u64) -> BackgroundCommandScope {
        let client = StorageV2Client::new(ClientConfig::new(
            "127.0.0.1", 1, &[0x42; 32], 1, Some(tenant),
        )).unwrap();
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
}
