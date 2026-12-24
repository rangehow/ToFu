//! Viewed-conversation-prioritized, order-preserving snapshot coalescing for
//! concurrent multi-CLI / Swarm persistence streams.
//!
//! When several background agents or external CLIs emit streaming snapshots at
//! once, committing every intermediate update in FIFO order stalls the thread
//! the user is actively watching. This module provides two pure primitives:
//!
//! 1. [`coalesce_stream_snapshots`]: drops superseded earlier snapshots of the
//!    same entity within one stream batch whenever no *first appearance* of
//!    another entity sits between them, preserving both stream order and
//!    first-appearance order.
//! 2. [`SnapshotCommitQueue`]: schedules ready streams across tiers without
//!    arbitrary concurrency limits or timing hyperparameters:
//!    - Tier 0: conversations currently watched by a live client (`is_viewed`)
//!    - Tier 1: non-delegated primary conversations
//!    - Tier 2: delegated Swarm / subagent streams
//!
//!    Fair round-robin (`served_seq`) rotates streams within each tier, and an
//!    unviewed tier receives a guaranteed fairness turn after serving a viewed
//!    burst so background workers never starve.

use std::collections::{HashMap, VecDeque};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotItem<T> {
    pub entity_key: String,
    pub payload: T,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CoalescedUnit<T> {
    pub kept: SnapshotItem<T>,
    pub superseded_count: usize,
}

/// Drop earlier snapshots of an entity when a later snapshot of the same entity
/// appears in `items` with no first appearance of a distinct entity in between.
/// Preserves stream order and exact first-appearance order of every entity.
pub fn coalesce_stream_snapshots<T>(items: Vec<SnapshotItem<T>>) -> Vec<CoalescedUnit<T>> {
    let len = items.len();
    if len <= 1 {
        return items
            .into_iter()
            .map(|kept| CoalescedUnit {
                kept,
                superseded_count: 0,
            })
            .collect();
    }

    let mut first_seen: HashMap<&str, usize> = HashMap::with_capacity(len);
    for (idx, item) in items.iter().enumerate() {
        first_seen.entry(item.entity_key.as_str()).or_insert(idx);
    }

    let mut survivor: Vec<usize> = (0..len).collect();
    let mut next_of_key: HashMap<&str, usize> = HashMap::with_capacity(first_seen.len());
    // Linear O(N) pass: any index `between` in `(idx + 1)..next` has
    // `first_seen[key_between] > idx` iff there exists a first-appearance index
    // `f` in `(idx + 1)..next`. Tracking the smallest first-appearance index
    // strictly after `idx` makes the check O(1).
    let mut next_first_appearance: usize = len;
    for idx in (0..len).rev() {
        let key = items[idx].entity_key.as_str();
        if let Some(&next) = next_of_key.get(key) {
            if next_first_appearance >= next {
                survivor[idx] = survivor[next];
            }
        }
        next_of_key.insert(key, idx);
        if first_seen[key] == idx {
            next_first_appearance = idx;
        }
    }

    let mut superseded_counts = vec![0usize; len];
    for (idx, &kept_idx) in survivor.iter().enumerate() {
        if kept_idx != idx {
            superseded_counts[kept_idx] += 1;
        }
    }

    items
        .into_iter()
        .enumerate()
        .filter_map(|(idx, item)| {
            (survivor[idx] == idx).then_some(CoalescedUnit {
                kept: item,
                superseded_count: superseded_counts[idx],
            })
        })
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamMeta {
    pub conversation_id: String,
    pub delegated: bool,
}

struct StreamSlot<T> {
    meta: StreamMeta,
    queue: VecDeque<SnapshotItem<T>>,
    served_seq: u64,
    skipped_turns: u64,
}

/// Multi-stream snapshot queue that drains viewed conversations first while
/// coalescing redundant same-entity updates per stream.
pub struct SnapshotCommitQueue<T> {
    streams: HashMap<String, StreamSlot<T>>,
    servings: u64,
}

impl<T> Default for SnapshotCommitQueue<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> SnapshotCommitQueue<T> {
    pub fn new() -> Self {
        Self {
            streams: HashMap::new(),
            servings: 0,
        }
    }

    pub fn enqueue(&mut self, meta: StreamMeta, entity_key: String, payload: T) {
        let slot = self
            .streams
            .entry(meta.conversation_id.clone())
            .or_insert_with(|| StreamSlot {
                meta,
                queue: VecDeque::new(),
                served_seq: 0,
                skipped_turns: 0,
            });
        slot.queue.push_back(SnapshotItem {
            entity_key,
            payload,
        });
    }

    pub fn is_empty(&self) -> bool {
        self.streams.values().all(|slot| slot.queue.is_empty())
    }

    /// Select the next highest-priority non-empty stream, coalesce all of its
    /// currently queued snapshots, and return `(conversation_id, coalesced_units)`.
    pub fn pop_next_stream<F>(&mut self, is_viewed: F) -> Option<(String, Vec<CoalescedUnit<T>>)>
    where
        F: Fn(&str) -> bool,
    {
        let total_ready = self
            .streams
            .values()
            .filter(|slot| !slot.queue.is_empty())
            .count();
        if total_ready == 0 {
            return None;
        }

        // Structural anti-starvation: once a stream has yielded to `total_ready`
        // other drains without being served, promote its tier by one step.
        let best_id = self
            .streams
            .iter()
            .filter(|(_, slot)| !slot.queue.is_empty())
            .min_by_key(|(id, slot)| {
                let base_tier: u8 = if is_viewed(id) {
                    0
                } else if slot.meta.delegated {
                    2
                } else {
                    1
                };
                let effective_tier = if slot.skipped_turns >= total_ready as u64 {
                    base_tier.saturating_sub(1)
                } else {
                    base_tier
                };
                (effective_tier, slot.served_seq, (*id).clone())
            })
            .map(|(id, _)| id.clone())?;

        self.servings += 1;
        let serving = self.servings;
        for (id, slot) in &mut self.streams {
            if id != &best_id && !slot.queue.is_empty() {
                slot.skipped_turns += 1;
            }
        }
        let slot = self.streams.get_mut(&best_id)?;
        slot.served_seq = serving;
        slot.skipped_turns = 0;
        let drained: Vec<SnapshotItem<T>> = slot.queue.drain(..).collect();
        let should_prune = slot.queue.is_empty();
        if should_prune {
            self.streams.remove(&best_id);
        }
        Some((best_id, coalesce_stream_snapshots(drained)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coalesces_repeated_entity_snapshots_while_preserving_first_appearance_order() {
        let items = vec![
            SnapshotItem {
                entity_key: "msg:1".into(),
                payload: "a",
            },
            SnapshotItem {
                entity_key: "msg:1".into(),
                payload: "ab",
            },
            SnapshotItem {
                entity_key: "tool:1".into(),
                payload: "run",
            },
            SnapshotItem {
                entity_key: "msg:1".into(),
                payload: "abc",
            },
            SnapshotItem {
                entity_key: "tool:1".into(),
                payload: "done",
            },
        ];
        let units = coalesce_stream_snapshots(items);
        // msg:1 first appears before tool:1; tool:1's earlier snapshot collapses
        // into its later one because msg:1 had already appeared before index 2,
        // keeping entity first-appearance order [msg:1, tool:1] intact.
        let summary: Vec<(&str, &str, usize)> = units
            .iter()
            .map(|u| {
                (
                    u.kept.entity_key.as_str(),
                    u.kept.payload,
                    u.superseded_count,
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                ("msg:1", "ab", 1),
                ("msg:1", "abc", 0),
                ("tool:1", "done", 1),
            ]
        );

        // A third entity appearing between two snapshots of tool:1 prevents
        // collapsing the earlier tool:1 past tool:2's first appearance.
        let three_entities = vec![
            SnapshotItem {
                entity_key: "msg:1".into(),
                payload: "a",
            },
            SnapshotItem {
                entity_key: "tool:1".into(),
                payload: "run",
            },
            SnapshotItem {
                entity_key: "tool:2".into(),
                payload: "new",
            },
            SnapshotItem {
                entity_key: "tool:1".into(),
                payload: "done",
            },
        ];
        let kept_keys: Vec<String> = coalesce_stream_snapshots(three_entities)
            .into_iter()
            .map(|u| u.kept.entity_key)
            .collect();
        assert_eq!(kept_keys, vec!["msg:1", "tool:1", "tool:2", "tool:1"]);

        // Once both entities have already appeared, later repeats collapse cleanly.
        let steady = vec![
            SnapshotItem {
                entity_key: "msg:1".into(),
                payload: "1",
            },
            SnapshotItem {
                entity_key: "msg:1".into(),
                payload: "2",
            },
            SnapshotItem {
                entity_key: "msg:1".into(),
                payload: "3",
            },
        ];
        let collapsed = coalesce_stream_snapshots(steady);
        assert_eq!(collapsed.len(), 1);
        assert_eq!(collapsed[0].kept.payload, "3");
        assert_eq!(collapsed[0].superseded_count, 2);
    }

    #[test]
    fn prioritizes_viewed_conversations_over_primary_and_delegated_without_starvation() {
        let mut queue = SnapshotCommitQueue::new();
        queue.enqueue(
            StreamMeta {
                conversation_id: "worker-1".into(),
                delegated: true,
            },
            "msg:w".into(),
            "w1",
        );
        queue.enqueue(
            StreamMeta {
                conversation_id: "main-bg".into(),
                delegated: false,
            },
            "msg:m".into(),
            "m1",
        );
        queue.enqueue(
            StreamMeta {
                conversation_id: "main-viewed".into(),
                delegated: false,
            },
            "msg:v".into(),
            "v1",
        );
        queue.enqueue(
            StreamMeta {
                conversation_id: "main-viewed".into(),
                delegated: false,
            },
            "msg:v".into(),
            "v2",
        );

        let is_viewed = |id: &str| id == "main-viewed";

        let (first_id, first_units) = queue.pop_next_stream(is_viewed).unwrap();
        assert_eq!(first_id, "main-viewed");
        assert_eq!(first_units.len(), 1);
        assert_eq!(first_units[0].kept.payload, "v2");
        assert_eq!(first_units[0].superseded_count, 1);

        let (second_id, _) = queue.pop_next_stream(is_viewed).unwrap();
        assert_eq!(second_id, "main-bg");

        let (third_id, _) = queue.pop_next_stream(is_viewed).unwrap();
        assert_eq!(third_id, "worker-1");
        assert!(queue.is_empty());
    }

    #[test]
    fn linear_coalescing_matches_quadratic_reference_on_exhaustive_patterns() {
        fn quadratic_reference(items: &[SnapshotItem<usize>]) -> Vec<(String, usize, usize)> {
            let len = items.len();
            let mut first_seen: HashMap<&str, usize> = HashMap::with_capacity(len);
            for (idx, item) in items.iter().enumerate() {
                first_seen.entry(item.entity_key.as_str()).or_insert(idx);
            }
            let mut survivor: Vec<usize> = (0..len).collect();
            let mut next_of_key: HashMap<&str, usize> = HashMap::new();
            for idx in (0..len).rev() {
                let key = items[idx].entity_key.as_str();
                if let Some(&next) = next_of_key.get(key) {
                    let can_replace = ((idx + 1)..next)
                        .all(|between| first_seen[items[between].entity_key.as_str()] <= idx);
                    if can_replace {
                        survivor[idx] = survivor[next];
                    }
                }
                next_of_key.insert(key, idx);
            }
            let mut superseded = vec![0usize; len];
            for (idx, &kept) in survivor.iter().enumerate() {
                if kept != idx {
                    superseded[kept] += 1;
                }
            }
            items
                .iter()
                .enumerate()
                .filter(|(idx, _)| survivor[*idx] == *idx)
                .map(|(idx, item)| (item.entity_key.clone(), item.payload, superseded[idx]))
                .collect()
        }

        let keys = ["a", "b", "c", "d"];
        // Exhaustively check all 4^6 = 4096 patterns of length 6 plus shorter lengths.
        for length in 0..=6 {
            let total = 4usize.pow(length as u32);
            for mut code in 0..total {
                let mut items = Vec::with_capacity(length);
                for i in 0..length {
                    let k = keys[code & 3];
                    code >>= 2;
                    items.push(SnapshotItem {
                        entity_key: k.to_owned(),
                        payload: i,
                    });
                }
                let expected = quadratic_reference(&items);
                let actual: Vec<(String, usize, usize)> = coalesce_stream_snapshots(items)
                    .into_iter()
                    .map(|u| (u.kept.entity_key, u.kept.payload, u.superseded_count))
                    .collect();
                assert_eq!(actual, expected);
            }
        }
    }
}
