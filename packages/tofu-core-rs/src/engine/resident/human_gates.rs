//! Owner-scoped pending human-gate registry and waiters.

use super::*;

pub(crate) type HumanGateCommit = Box<
    dyn Fn(&str, Option<&LiveGuidanceCommand>) -> Result<Value, super::super::ports::StoreError>
        + Send
        + Sync,
>;

pub(super) struct HumanGateSlot {
    target: Option<LiveGuidanceTarget>,
    commit: Option<HumanGateCommit>,
    cancel: CancelToken,
    answer: Mutex<Option<String>>,
    answered: Condvar,
}

/// Owner-scoped registry of pending human guidance gates that block a Turn
/// until resolved via `command_control_v1` `guidance_answer`.
#[derive(Default)]
pub struct PendingHumanGateRegistry {
    pub(super) gates: Mutex<HashMap<(u64, String), Arc<HumanGateSlot>>>,
}

impl PendingHumanGateRegistry {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Open one pending gate for an owner and guidance ID. An existing waiter
    /// keeps its registration until an answer arrives or the waiter drops.
    pub fn open_gate(
        self: &Arc<Self>,
        owner_user_id: u64,
        guidance_id: impl Into<String>,
        cancel: &CancelToken,
    ) -> Option<HumanGateWaiter> {
        self.register_gate(owner_user_id, guidance_id.into(), cancel, None, None)
    }

    pub(crate) fn open_scoped_gate(
        self: &Arc<Self>,
        owner_user_id: u64,
        guidance_id: String,
        cancel: &CancelToken,
        target: Option<LiveGuidanceTarget>,
        commit: HumanGateCommit,
    ) -> Option<HumanGateWaiter> {
        self.register_gate(owner_user_id, guidance_id, cancel, target, Some(commit))
    }

    fn register_gate(
        self: &Arc<Self>,
        owner_user_id: u64,
        guidance_id: String,
        cancel: &CancelToken,
        target: Option<LiveGuidanceTarget>,
        commit: Option<HumanGateCommit>,
    ) -> Option<HumanGateWaiter> {
        let key = (owner_user_id, guidance_id);
        let mut gates = self.gates.lock().unwrap_or_else(|e| e.into_inner());
        let Entry::Vacant(entry) = gates.entry(key.clone()) else {
            return None;
        };
        let slot = Arc::new(HumanGateSlot {
            target,
            commit,
            cancel: cancel.clone(),
            answer: Mutex::new(None),
            answered: Condvar::new(),
        });
        entry.insert(Arc::clone(&slot));
        Some(HumanGateWaiter {
            registry: Arc::downgrade(self),
            key,
            slot,
        })
    }

    /// Deliver the first answer to the owner's still-pending waiter.
    pub fn resolve_owned(
        &self,
        owner_user_id: u64,
        guidance_id: &str,
        response: &str,
    ) -> Option<Value> {
        self.answer_owned(owner_user_id, guidance_id, response)
            .ok()
            .flatten()
    }

    /// Commit a scoped answer before waking the tool. A refused write leaves
    /// the active question available for an owner retry.
    pub fn answer_owned(
        &self,
        owner_user_id: u64,
        guidance_id: &str,
        response: &str,
    ) -> Result<Option<Value>, super::super::ports::StoreError> {
        self.answer_gate(owner_user_id, guidance_id, response, None)
    }

    /// Only the exact tenant and Turn registered by the running ask_human can receive this command.
    pub fn answer_attended(
        &self,
        owner_user_id: u64,
        guidance_id: &str,
        response: &str,
        command: &LiveGuidanceCommand,
    ) -> Result<Option<Value>, super::super::ports::StoreError> {
        self.answer_gate(owner_user_id, guidance_id, response, Some(command))
    }

    fn answer_gate(
        &self,
        owner_user_id: u64,
        guidance_id: &str,
        response: &str,
        command: Option<&LiveGuidanceCommand>,
    ) -> Result<Option<Value>, super::super::ports::StoreError> {
        let key = (owner_user_id, guidance_id.to_owned());
        let slot = self
            .gates
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            .cloned();
        let Some(slot) = slot else { return Ok(None) };
        if command.is_some_and(|command| {
            !command.is_valid() || slot.target.as_ref() != Some(&command.target)
        }) {
            return Ok(None);
        }
        let mut answer = slot.answer.lock().unwrap_or_else(|e| e.into_inner());
        let current = self
            .gates
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            .is_some_and(|active| Arc::ptr_eq(active, &slot));
        if !current {
            return Ok(None);
        }
        if slot.cancel.is_cancelled() {
            self.gates
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&key);
            return Ok(None);
        }
        let receipt = slot
            .commit
            .as_ref()
            .map(|commit| commit(response, command))
            .transpose()?;
        self.gates
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&key);
        *answer = Some(response.to_owned());
        slot.answered.notify_all();
        Ok(Some(if command.is_some() {
            json!({"resolved": true, "acceptance":receipt})
        } else {
            json!({"resolved": true})
        }))
    }
}

pub struct HumanGateWaiter {
    pub(super) registry: Weak<PendingHumanGateRegistry>,
    pub(super) key: (u64, String),
    pub(super) slot: Arc<HumanGateSlot>,
}

impl HumanGateWaiter {
    pub fn wait_timeout(&self, timeout: Duration) -> Option<String> {
        let guard = self.slot.answer.lock().unwrap_or_else(|e| e.into_inner());
        let (guard, _) = self
            .slot
            .answered
            .wait_timeout_while(guard, timeout, |answer| answer.is_none())
            .unwrap_or_else(|e| e.into_inner());
        guard.clone()
    }
}

impl Drop for HumanGateWaiter {
    fn drop(&mut self) {
        if let Some(registry) = self.registry.upgrade() {
            let _answer = self.slot.answer.lock().unwrap_or_else(|e| e.into_inner());
            let mut gates = registry.gates.lock().unwrap_or_else(|e| e.into_inner());
            if gates
                .get(&self.key)
                .is_some_and(|slot| Arc::ptr_eq(slot, &self.slot))
            {
                gates.remove(&self.key);
            }
        }
    }
}
