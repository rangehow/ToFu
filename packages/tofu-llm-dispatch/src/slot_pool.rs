//! Stateful live-slot pool index with per-provider, configured-only, and
//! key-health credential namespace views.
//!
//! Pure-Rust authority for `lib/llm_dispatch/slot_pool.py`:
//!   - O(|own|) withdraw by slot integer IDs so Python never walks foreign slots
//!   - Ordered membership preservation across publish/withdraw/replace
//!   - Per-namespace sorted `key_stats_key_name` index with refcounted removal

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SlotPoolEntryInput {
    pub slot_id: u64,
    #[serde(default)]
    pub provider_id: String,
    #[serde(default)]
    pub request_scoped: bool,
    #[serde(default)]
    pub key_stats_namespace: String,
    #[serde(default)]
    pub key_stats_key_name: String,
}

#[derive(Clone, Debug)]
struct PoolSlotRecord {
    slot_id: u64,
    provider_id: String,
    request_scoped: bool,
}

#[derive(Clone, Debug, Default)]
struct KeyHealthCredentials {
    counts: HashMap<String, BTreeMap<String, usize>>,
    names: HashMap<String, Vec<String>>,
    identity: HashMap<u64, (String, String)>,
}

impl KeyHealthCredentials {
    fn names(&self, namespace: &str) -> Vec<String> {
        self.names.get(namespace).cloned().unwrap_or_default()
    }

    fn compact(&mut self) {
        self.identity.shrink_to_fit();
        for counts in self.counts.values_mut() {
            let _ = counts.len();
        }
        self.counts.shrink_to_fit();
        self.names.shrink_to_fit();
    }

    fn add(&mut self, entries: &[SlotPoolEntryInput]) {
        let counted: Vec<(u64, (String, String))> = entries
            .iter()
            .map(|e| {
                let ident = self.identity.get(&e.slot_id).cloned().unwrap_or_else(|| {
                    (e.key_stats_namespace.clone(), e.key_stats_key_name.clone())
                });
                (e.slot_id, ident)
            })
            .collect();
        let mut changed: HashSet<String> = HashSet::new();
        for (slot_id, ident) in counted {
            self.identity.insert(slot_id, ident.clone());
            self.adjust(&ident, 1, &mut changed);
        }
        self.publish(&changed);
    }

    fn remove(&mut self, slot_ids: &[u64]) {
        let mut changed: HashSet<String> = HashSet::new();
        for &sid in slot_ids {
            if let Some(ident) = self.identity.get(&sid).cloned() {
                self.adjust(&ident, -1, &mut changed);
            }
        }
        for &sid in slot_ids {
            self.identity.remove(&sid);
        }
        self.publish(&changed);
    }

    fn adjust(&mut self, identity: &(String, String), step: isize, changed: &mut HashSet<String>) {
        let (namespace, name) = identity;
        if name.is_empty() {
            return;
        }
        let counts = self.counts.entry(namespace.clone()).or_default();
        let before = counts.get(name).copied().unwrap_or(0);
        let after = (before as isize + step).max(0) as usize;
        if after > 0 {
            counts.insert(name.clone(), after);
        } else {
            counts.remove(name);
        }
        if before == 0 || after == 0 {
            changed.insert(namespace.clone());
        }
    }

    fn publish(&mut self, changed: &HashSet<String>) {
        for ns in changed {
            let is_empty = self.counts.get(ns).is_none_or(BTreeMap::is_empty);
            if is_empty {
                self.counts.remove(ns);
                self.names.remove(ns);
            } else if let Some(counts) = self.counts.get(ns) {
                self.names
                    .insert(ns.clone(), counts.keys().cloned().collect());
            }
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct SlotPoolIndex {
    entries: BTreeMap<u64, PoolSlotRecord>,
    positions: HashMap<u64, Vec<u64>>,
    next_position: u64,
    by_provider: HashMap<String, Vec<u64>>,
    configured: Vec<u64>,
    key_health: KeyHealthCredentials,
}

impl SlotPoolIndex {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn replace(&mut self, slots: &[SlotPoolEntryInput]) {
        self.entries.clear();
        self.positions.clear();
        self.by_provider.clear();
        self.configured.clear();
        self.key_health = KeyHealthCredentials::default();
        self.next_position = 0;

        self.key_health.add(slots);
        for item in slots {
            let pos = self.next_position;
            self.next_position += 1;
            self.entries.insert(
                pos,
                PoolSlotRecord {
                    slot_id: item.slot_id,
                    provider_id: item.provider_id.clone(),
                    request_scoped: item.request_scoped,
                },
            );
            self.positions.entry(item.slot_id).or_default().push(pos);
            self.by_provider
                .entry(item.provider_id.clone())
                .or_default()
                .push(item.slot_id);
            if !item.request_scoped {
                self.configured.push(item.slot_id);
            }
        }
    }

    pub fn publish(&mut self, slots: &[SlotPoolEntryInput]) {
        self.key_health.add(slots);
        for item in slots {
            let pos = self.next_position;
            self.next_position += 1;
            self.entries.insert(
                pos,
                PoolSlotRecord {
                    slot_id: item.slot_id,
                    provider_id: item.provider_id.clone(),
                    request_scoped: item.request_scoped,
                },
            );
            self.positions.entry(item.slot_id).or_default().push(pos);
            self.by_provider
                .entry(item.provider_id.clone())
                .or_default()
                .push(item.slot_id);
            if !item.request_scoped {
                self.configured.push(item.slot_id);
            }
        }
    }

    /// Remove all occurrences of `slot_ids` in O(|own|) without walking foreign requests.
    /// Returns the deduplicated set of `slot_id`s that were present.
    pub fn withdraw(&mut self, slot_ids: &[u64]) -> Vec<u64> {
        let targets: BTreeSet<u64> = slot_ids.iter().copied().collect();
        if targets.is_empty() {
            return Vec::new();
        }
        let mut dropped_ids: Vec<u64> = Vec::new();
        let mut removed: HashSet<u64> = HashSet::new();
        let mut affected_providers: HashSet<String> = HashSet::new();
        let mut touched_configured = false;

        for &sid in &targets {
            if let Some(positions) = self.positions.remove(&sid) {
                if !positions.is_empty() {
                    removed.insert(sid);
                    for pos in positions {
                        if let Some(rec) = self.entries.remove(&pos) {
                            dropped_ids.push(rec.slot_id);
                            affected_providers.insert(rec.provider_id);
                            if !rec.request_scoped {
                                touched_configured = true;
                            }
                        }
                    }
                }
            }
        }
        if dropped_ids.is_empty() {
            return Vec::new();
        }
        for pid in affected_providers {
            if let Some(bucket) = self.by_provider.get(&pid) {
                let next: Vec<u64> = bucket
                    .iter()
                    .copied()
                    .filter(|sid| !removed.contains(sid))
                    .collect();
                if next.is_empty() {
                    self.by_provider.remove(&pid);
                } else {
                    self.by_provider.insert(pid, next);
                }
            }
        }
        if touched_configured {
            self.configured.retain(|sid| !removed.contains(sid));
        }
        self.key_health.remove(&dropped_ids);
        if self.entries.len() == self.configured.len() {
            self.positions.shrink_to_fit();
            self.by_provider.shrink_to_fit();
            self.key_health.compact();
        }
        let mut out: Vec<u64> = removed.into_iter().collect();
        out.sort_unstable();
        out
    }

    pub fn scope(&self, pin: Option<&str>) -> Vec<u64> {
        match pin {
            Some(p) if !p.is_empty() => self.by_provider.get(p).cloned().unwrap_or_default(),
            _ => self.configured.clone(),
        }
    }

    pub fn by_provider(&self, provider_id: &str) -> Vec<u64> {
        self.by_provider
            .get(provider_id)
            .cloned()
            .unwrap_or_default()
    }

    pub fn key_names(&self, namespace: &str) -> Vec<String> {
        self.key_health.names(namespace)
    }

    pub fn ordered_ids(&self) -> Vec<u64> {
        self.entries.values().map(|r| r.slot_id).collect()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: u64, provider: &str, req_scoped: bool, ns: &str, key: &str) -> SlotPoolEntryInput {
        SlotPoolEntryInput {
            slot_id: id,
            provider_id: provider.into(),
            request_scoped: req_scoped,
            key_stats_namespace: ns.into(),
            key_stats_key_name: key.into(),
        }
    }

    #[test]
    fn slot_pool_publish_scope_key_names_and_withdraw() {
        let mut pool = SlotPoolIndex::new();
        pool.replace(&[
            entry(1, "p1", false, "u1:p1", "k_b"),
            entry(2, "p1", false, "u1:p1", "k_a"),
        ]);
        assert_eq!(pool.len(), 2);
        assert_eq!(pool.scope(None), vec![1, 2]);
        assert_eq!(pool.scope(Some("p1")), vec![1, 2]);
        assert_eq!(pool.key_names("u1:p1"), vec!["k_a", "k_b"]);

        // Publish request-scoped slots
        pool.publish(&[
            entry(10, "req:1", true, "u1:p1", "k_c"),
            entry(11, "req:1", true, "u1:p1", "k_a"),
        ]);
        assert_eq!(pool.len(), 4);
        assert_eq!(pool.scope(None), vec![1, 2]);
        assert_eq!(pool.scope(Some("req:1")), vec![10, 11]);
        assert_eq!(pool.ordered_ids(), vec![1, 2, 10, 11]);
        assert_eq!(pool.key_names("u1:p1"), vec!["k_a", "k_b", "k_c"]);

        // Withdraw request-scoped slots — k_a stays because slot 2 still uses it, k_c disappears
        let removed = pool.withdraw(&[10, 11, 999]);
        assert_eq!(removed, vec![10, 11]);
        assert_eq!(pool.len(), 2);
        assert_eq!(pool.by_provider("req:1"), Vec::<u64>::new());
        assert_eq!(pool.key_names("u1:p1"), vec!["k_a", "k_b"]);
        assert_eq!(pool.ordered_ids(), vec![1, 2]);
    }
}
