//! Bounded `ResourceClass::Retention` table for settled task views in
//! [`super::ActiveTurnRegistry`].
//!
//! Mirrors `packages/tofu-server/src/execution_host/host.rs`'s `SettledTable`
//! retention contract (`TOFU_CHAT_TASK_TERMINAL_TTL_SECONDS` in
//! `contracts/resource_policy_v1.json`, plus bounded in-memory capacity).
//! Eviction is strictly retention-only (durable storage owns authoritative
//! terminal Turn records) and never limits or refuses active Turns.

use serde_json::Value;
use std::collections::{HashMap, VecDeque};

/// Default `ResourceClass::Retention` TTL for in-memory settled task receipts
/// (matches `TOFU_CHAT_TASK_TERMINAL_TTL_SECONDS` in `contracts/resource_policy_v1.json`
/// and `packages/tofu-server/src/execution_host/host.rs`).
const DEFAULT_SETTLED_RETENTION_TTL_SECONDS: u64 = 600;
/// Bounded `ResourceClass::Retention` capacity for in-memory settled receipts
/// (matches `packages/tofu-server/src/execution_host/host.rs`).
/// Eviction is strictly retention-only and never limits active Turns.
const DEFAULT_SETTLED_RETENTION_MAX_ENTRIES: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct SettledRetentionPolicy {
    pub(super) ttl_ms: u64,
    pub(super) max_entries: usize,
}

impl SettledRetentionPolicy {
    pub(super) fn from_env() -> Self {
        let ttl_secs = std::env::var("TOFU_CHAT_TASK_TERMINAL_TTL_SECONDS")
            .ok()
            .and_then(|raw| raw.trim().parse::<u64>().ok())
            .filter(|secs| *secs > 0)
            .unwrap_or(DEFAULT_SETTLED_RETENTION_TTL_SECONDS);
        Self {
            ttl_ms: ttl_secs.saturating_mul(1_000),
            max_entries: DEFAULT_SETTLED_RETENTION_MAX_ENTRIES,
        }
    }
}

pub(super) struct SettledTaskEntry {
    pub(super) owner_user_id: u64,
    pub(super) started_at_ms: u64,
    pub(super) finished_at_ms: u64,
    pub(super) task_id: String,
    pub(super) snapshot: Value,
    retention_gen: u64,
}

impl SettledTaskEntry {
    pub(super) fn new(
        owner_user_id: u64,
        started_at_ms: u64,
        finished_at_ms: u64,
        task_id: String,
        snapshot: Value,
    ) -> Self {
        Self {
            owner_user_id,
            started_at_ms,
            finished_at_ms,
            task_id,
            snapshot,
            retention_gen: 0,
        }
    }
}

/// Bounded `ResourceClass::Retention` cache over settled Turn snapshots.
/// Evicts settled rows once they age past `policy.ttl_ms` or exceed
/// `policy.max_entries` (oldest-first) so long-running `tofu-engine` daemons
/// never leak memory or bloat `list_tasks_owned()`.
pub(super) struct SettledTurnsTable {
    by_id: HashMap<String, SettledTaskEntry>,
    order: VecDeque<(u64, String, u64)>,
    next_gen: u64,
    policy: SettledRetentionPolicy,
}

impl Default for SettledTurnsTable {
    fn default() -> Self {
        Self::new(SettledRetentionPolicy::from_env())
    }
}

impl SettledTurnsTable {
    pub(super) fn new(policy: SettledRetentionPolicy) -> Self {
        Self {
            by_id: HashMap::new(),
            order: VecDeque::new(),
            next_gen: 0,
            policy,
        }
    }

    pub(super) fn get(&self, task_id: &str) -> Option<&SettledTaskEntry> {
        self.by_id.get(task_id)
    }

    pub(super) fn values(
        &self,
    ) -> std::collections::hash_map::Values<'_, String, SettledTaskEntry> {
        self.by_id.values()
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.by_id.len()
    }

    pub(super) fn remove(&mut self, task_id: &str) -> Option<SettledTaskEntry> {
        let removed = self.by_id.remove(task_id);
        self.prune_dead_front();
        removed
    }

    pub(super) fn insert(&mut self, task_id: String, mut entry: SettledTaskEntry, now_ms: u64) {
        self.evict_expired(now_ms);
        if self.policy.max_entries == 0 {
            self.by_id.remove(&task_id);
            return;
        }
        self.next_gen = self.next_gen.wrapping_add(1);
        let gen = self.next_gen;
        entry.retention_gen = gen;
        let finished_at_ms = entry.finished_at_ms;
        self.by_id.insert(task_id.clone(), entry);
        self.order.push_back((gen, task_id, finished_at_ms));
        self.evict_overflow();
    }

    pub(super) fn evict_expired(&mut self, now_ms: u64) {
        while let Some((gen, task_id, finished_at_ms)) = self.order.front() {
            let is_live = self
                .by_id
                .get(task_id.as_str())
                .is_some_and(|entry| entry.retention_gen == *gen);
            if !is_live {
                self.order.pop_front();
                continue;
            }
            if now_ms.saturating_sub(*finished_at_ms) >= self.policy.ttl_ms {
                let Some((_, expired_id, _)) = self.order.pop_front() else {
                    break;
                };
                self.by_id.remove(&expired_id);
            } else {
                break;
            }
        }
        self.compact_order_if_sparse();
    }

    fn evict_overflow(&mut self) {
        while self.by_id.len() > self.policy.max_entries {
            let Some((gen, task_id, _)) = self.order.pop_front() else {
                break;
            };
            if self
                .by_id
                .get(&task_id)
                .is_some_and(|entry| entry.retention_gen == gen)
            {
                self.by_id.remove(&task_id);
            }
        }
        self.compact_order_if_sparse();
    }

    fn prune_dead_front(&mut self) {
        while let Some((gen, task_id, _)) = self.order.front() {
            let is_live = self
                .by_id
                .get(task_id.as_str())
                .is_some_and(|entry| entry.retention_gen == *gen);
            if is_live {
                break;
            }
            self.order.pop_front();
        }
    }

    fn compact_order_if_sparse(&mut self) {
        if self.order.len() > self.by_id.len().saturating_mul(2).saturating_add(64) {
            self.order.retain(|(gen, task_id, _)| {
                self.by_id
                    .get(task_id.as_str())
                    .is_some_and(|entry| entry.retention_gen == *gen)
            });
        }
    }
}

#[cfg(test)]
impl super::ActiveTurnRegistry {
    pub(super) fn with_settled_retention_for_test(
        policy: SettledRetentionPolicy,
    ) -> std::sync::Arc<Self> {
        let mut reg = Self::default();
        reg.settled_turns = std::sync::Mutex::new(SettledTurnsTable::new(policy));
        std::sync::Arc::new(reg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::cancel::CancelToken;
    use crate::engine::resident::{ActiveTurnRegistration, ActiveTurnRegistry};
    use serde_json::json;

    fn sample_entry(task_id: &str, finished_at_ms: u64) -> SettledTaskEntry {
        SettledTaskEntry::new(
            7,
            finished_at_ms.saturating_sub(10),
            finished_at_ms,
            task_id.to_owned(),
            json!({"id": task_id, "settled": true}),
        )
    }

    #[test]
    fn settled_turns_table_evicts_expired_entries_past_ttl() {
        let mut table = SettledTurnsTable::new(SettledRetentionPolicy {
            ttl_ms: 1_000,
            max_entries: 64,
        });
        table.insert("t1".into(), sample_entry("t1", 10_000), 10_000);
        table.insert("t2".into(), sample_entry("t2", 10_500), 10_500);
        assert_eq!(table.len(), 2);

        // At t=11_000, t1 aged 1000ms (>= ttl_ms) while t2 aged 500ms (< ttl_ms).
        table.evict_expired(11_000);
        assert!(table.get("t1").is_none());
        assert!(table.get("t2").is_some());
        assert_eq!(table.len(), 1);

        // At t=11_500, t2 also expires on next insert/sweep.
        table.insert("t3".into(), sample_entry("t3", 11_500), 11_500);
        assert!(table.get("t2").is_none());
        assert!(table.get("t3").is_some());
        assert_eq!(table.len(), 1);
    }

    #[test]
    fn settled_turns_table_evicts_oldest_entries_beyond_max_capacity() {
        let mut table = SettledTurnsTable::new(SettledRetentionPolicy {
            ttl_ms: 600_000,
            max_entries: 3,
        });
        for i in 1..=6u64 {
            let id = format!("t{i}");
            table.insert(id.clone(), sample_entry(&id, 1_000 + i), 1_000 + i);
        }
        assert_eq!(table.len(), 3);
        assert!(table.get("t1").is_none());
        assert!(table.get("t2").is_none());
        assert!(table.get("t3").is_none());
        assert!(table.get("t4").is_some());
        assert!(table.get("t5").is_some());
        assert!(table.get("t6").is_some());
    }

    #[test]
    fn settled_turns_table_superseding_same_task_id_does_not_evict_fresh_entry() {
        let mut table = SettledTurnsTable::new(SettledRetentionPolicy {
            ttl_ms: 1_000,
            max_entries: 2,
        });
        table.insert("t1".into(), sample_entry("t1", 10_000), 10_000);
        table.insert("t2".into(), sample_entry("t2", 10_200), 10_200);
        // Re-settle t1 at a fresher timestamp.
        table.insert("t1".into(), sample_entry("t1", 10_900), 10_900);
        // At 11_300: old t1 generation is dead, t2 is expired (1100ms), fresh t1 (400ms) survives!
        table.evict_expired(11_300);
        assert!(table.get("t2").is_none());
        assert_eq!(
            table.get("t1").map(|e| e.finished_at_ms),
            Some(10_900),
            "fresh re-settled entry must survive expiration of superseded generation"
        );
    }

    #[test]
    fn active_turn_registry_evicts_excess_settled_turns_without_limiting_active_turns() {
        let registry =
            ActiveTurnRegistry::with_settled_retention_for_test(SettledRetentionPolicy {
                ttl_ms: 600_000,
                max_entries: 2,
            });
        for i in 1..=5 {
            let guard = registry
                .register(ActiveTurnRegistration {
                    owner_user_id: 9,
                    task_id: format!("settled-{i}"),
                    conversation_id: "conv-1".into(),
                    turn_id: format!("turn-{i}"),
                    attempt_id: format!("att-{i}"),
                    status: "running".into(),
                    cancel: CancelToken::new(),
                    pid: None,
                })
                .expect("active turns must never be capped");
            drop(guard);
        }
        let settled = registry.list_tasks_owned(9, true);
        let ids: Vec<&str> = settled
            .iter()
            .filter_map(|v| v.get("id").and_then(Value::as_str))
            .collect();
        assert_eq!(
            ids.len(),
            2,
            "settled retention must cap at max_entries=2: {ids:?}"
        );
        assert!(ids.contains(&"settled-4"), "{ids:?}");
        assert!(ids.contains(&"settled-5"), "{ids:?}");
        assert!(
            registry.remove_settled_task_owned(9, "settled-1").is_none(),
            "evicted settled task must no longer exist in memory"
        );
    }
}
