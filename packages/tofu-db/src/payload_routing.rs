//! Reconstructible hash-prefix routing for one installed payload catalog.
//!
//! BlockStore publishes this with the manifest under the same lock boundary.
//! Verified segment indexes provide prefixes; missing/over-budget indexes stay
//! in an explicit fallback set. No negative routing result can hide a segment
//! that was not indexed. Retirement drops all routes from the old catalog.
//! An over-budget verified segment keeps only its immutable prefix count, so a
//! later catalog install re-reads its index only when that route can fit.
//! A catalog publication moves the installed routes in place (`advance`), so
//! its cost follows the segments it changes, not the catalog it keeps.
use crate::block::BlockId;
use crate::payload_manifest::{PayloadManifest, PayloadSegmentReference};
use crate::payload_segment::{PayloadSegment, PayloadSegmentStore};
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use uuid::Uuid;

/// Budget charged per routed prefix.
const PREFIX_ROUTE_BYTES: usize = 256;

/// Compact list of interned segment slots for one 16-bit block-ID prefix.
/// Single-segment prefixes stay inline with zero heap allocation; multi-segment
/// prefixes store 2-byte `u16` slot indices instead of 104-byte references.
enum PrefixSlots {
    Single(u16),
    Many(Vec<u16>),
}

impl PrefixSlots {
    fn as_slice(&self) -> &[u16] {
        match self {
            Self::Single(slot) => std::slice::from_ref(slot),
            Self::Many(slots) => slots.as_slice(),
        }
    }

    #[cfg(test)]
    fn heap_bytes(&self) -> usize {
        match self {
            Self::Single(_) => 0,
            Self::Many(slots) => slots.capacity() * std::mem::size_of::<u16>(),
        }
    }

    fn push(&mut self, slot: u16) {
        match self {
            Self::Single(first) => {
                *self = Self::Many(vec![*first, slot]);
            }
            Self::Many(slots) => slots.push(slot),
        }
    }

    /// Removes `slot`. Returns `true` if this entry is now empty and should be
    /// removed from the prefix map.
    fn remove(&mut self, slot: u16) -> bool {
        match self {
            Self::Single(existing) => *existing == slot,
            Self::Many(slots) => {
                if let Some(pos) = slots.iter().position(|&candidate| candidate == slot) {
                    slots.swap_remove(pos);
                }
                match slots.as_slice() {
                    [] => true,
                    [only] => {
                        *self = Self::Single(*only);
                        false
                    }
                    _ => {
                        if slots.capacity() > slots.len().saturating_mul(2) {
                            slots.shrink_to_fit();
                        }
                        false
                    }
                }
            }
        }
    }
}

#[derive(Default)]
pub(crate) struct PayloadRouting {
    /// Interned routed segment references indexed by compact `u16` slot ID so
    /// per-prefix lists store 2-byte slot indices instead of 104-byte copies.
    slots: Vec<Option<PayloadSegmentReference>>,
    free_slots: Vec<u16>,
    indexed: HashMap<Uuid, (u16, Arc<Vec<u16>>)>,
    prefixes: HashMap<u16, PrefixSlots>,
    fallback: Vec<PayloadSegmentReference>,
    /// Distinct-prefix counts of verified fallback segments, at most one per
    /// catalogued segment.
    fallback_prefix_counts: HashMap<Uuid, (PayloadSegmentReference, usize)>,
    /// Budget the indexed routes hold.
    routed_bytes: usize,
}

impl PayloadRouting {
    pub(crate) fn routed_bytes(&self) -> usize {
        self.routed_bytes
    }

    /// True when every segment currently in `manifest` is already accounted for
    /// (either routed or fallback) with an exact matching witness.
    pub(crate) fn covers_manifest(&self, manifest: &PayloadManifest) -> bool {
        if self.indexed.len() + self.fallback.len() != manifest.segments.len() {
            return false;
        }
        let mut fallback_by_id: Option<HashMap<Uuid, &PayloadSegmentReference>> = None;
        for reference in &manifest.segments {
            if let Some((slot, _)) = self.indexed.get(&reference.segment_id) {
                if self.slots.get(usize::from(*slot)).and_then(Option::as_ref) == Some(reference) {
                    continue;
                }
                return false;
            }
            let fallback = fallback_by_id.get_or_insert_with(|| {
                self.fallback
                    .iter()
                    .map(|entry| (entry.segment_id, entry))
                    .collect()
            });
            if fallback.get(&reference.segment_id) != Some(&reference) {
                return false;
            }
        }
        true
    }

    #[cfg(test)]
    pub(crate) fn resident_bytes(&self) -> usize {
        let slots_bytes =
            self.slots.capacity() * std::mem::size_of::<Option<PayloadSegmentReference>>();
        let free_slots_bytes = self.free_slots.capacity() * std::mem::size_of::<u16>();
        let indexed_bytes = self.indexed.capacity()
            * (std::mem::size_of::<Uuid>() + std::mem::size_of::<(u16, Arc<Vec<u16>>)>())
            + self
                .indexed
                .values()
                .map(|(_, list)| list.capacity() * std::mem::size_of::<u16>())
                .sum::<usize>();
        let prefixes_bytes = self.prefixes.capacity()
            * (std::mem::size_of::<u16>() + std::mem::size_of::<PrefixSlots>())
            + self
                .prefixes
                .values()
                .map(PrefixSlots::heap_bytes)
                .sum::<usize>();
        let fallback_bytes =
            self.fallback.capacity() * std::mem::size_of::<PayloadSegmentReference>();
        let fallback_counts_bytes = self.fallback_prefix_counts.capacity()
            * (std::mem::size_of::<Uuid>()
                + std::mem::size_of::<(PayloadSegmentReference, usize)>());
        slots_bytes
            + free_slots_bytes
            + indexed_bytes
            + prefixes_bytes
            + fallback_bytes
            + fallback_counts_bytes
    }

    fn indexed_reference(
        &self,
        segment_id: &Uuid,
    ) -> Option<(&PayloadSegmentReference, &Arc<Vec<u16>>)> {
        let (slot, prefixes) = self.indexed.get(segment_id)?;
        let reference = self.slots.get(usize::from(*slot))?.as_ref()?;
        Some((reference, prefixes))
    }

    fn alloc_slot(&mut self, reference: PayloadSegmentReference) -> Option<u16> {
        if let Some(slot) = self.free_slots.pop() {
            self.slots[usize::from(slot)] = Some(reference);
            return Some(slot);
        }
        let slot = u16::try_from(self.slots.len()).ok()?;
        self.slots.push(Some(reference));
        Some(slot)
    }

    /// Reuse an index the recovery pass already verified. Keep only prefixes
    /// admitted by the same routing budget; all others remain explicit fallback.
    pub(crate) fn remember_verified(
        &mut self,
        reference: PayloadSegmentReference,
        segment: &PayloadSegment,
        remaining: &mut usize,
    ) {
        if *remaining < PREFIX_ROUTE_BYTES {
            return;
        }
        let prefixes: BTreeSet<u16> = segment
            .block_ids()
            .map(|id| u16::from_be_bytes([id.0[0], id.0[1]]))
            .collect();
        let cost = prefixes.len().saturating_mul(PREFIX_ROUTE_BYTES);
        if cost > *remaining {
            self.fallback_prefix_counts
                .insert(reference.segment_id, (reference, prefixes.len()));
            return;
        }
        let Some(slot) = self.alloc_slot(reference) else {
            self.fallback_prefix_counts
                .insert(reference.segment_id, (reference, prefixes.len()));
            return;
        };
        *remaining -= cost;
        self.indexed.insert(
            reference.segment_id,
            (slot, Arc::new(prefixes.into_iter().collect())),
        );
    }

    /// Routes for `manifest`, reusing what `previous` (the installed routes)
    /// or `verified` (indexes this publication already read) know about each
    /// segment before reading any index.
    pub(crate) fn build(
        manifest: &PayloadManifest,
        store: Option<&PayloadSegmentStore>,
        previous: &Self,
        verified: &Self,
        budget: usize,
        read_indexes: bool,
    ) -> Self {
        let mut routing = Self::default();
        let mut remaining = budget;
        for reference in &manifest.segments {
            let known_count = [previous, verified].into_iter().find_map(|known| {
                known
                    .fallback_prefix_counts
                    .get(&reference.segment_id)
                    .filter(|(old, _)| old == reference)
                    .map(|(_, count)| *count)
            });
            let prefixes = [previous, verified]
                .into_iter()
                .find_map(|known| {
                    known
                        .indexed_reference(&reference.segment_id)
                        .filter(|(old, _)| *old == reference)
                        .map(|(_, prefixes)| Arc::clone(prefixes))
                })
                .or_else(|| {
                    if !read_indexes || remaining < PREFIX_ROUTE_BYTES {
                        return None;
                    }
                    if known_count
                        .is_some_and(|count| count.saturating_mul(PREFIX_ROUTE_BYTES) > remaining)
                    {
                        return None;
                    }
                    let segment = store?.open_segment(reference.segment_id).ok()?;
                    if PayloadSegmentReference::new(
                        segment.metadata(),
                        segment.first_block_id(),
                        segment.last_block_id(),
                    )
                    .ok()
                    .as_ref()
                        != Some(reference)
                    {
                        return None;
                    }
                    let prefixes: BTreeSet<u16> = segment
                        .block_ids()
                        .map(|id| u16::from_be_bytes([id.0[0], id.0[1]]))
                        .collect();
                    Some(Arc::new(prefixes.into_iter().collect()))
                });
            let prefix_count = prefixes
                .as_ref()
                .map(|prefixes| prefixes.len())
                .or(known_count);
            let Some(prefixes) = prefixes
                .filter(|prefixes| prefixes.len().saturating_mul(PREFIX_ROUTE_BYTES) <= remaining)
            else {
                routing.fallback.push(*reference);
                if let Some(count) = prefix_count {
                    routing
                        .fallback_prefix_counts
                        .insert(reference.segment_id, (*reference, count));
                }
                continue;
            };
            remaining -= prefixes.len() * PREFIX_ROUTE_BYTES;
            routing.route(*reference, prefixes);
        }
        routing
    }

    /// Segments of `manifest` that neither these routes nor `verified` route
    /// or count, while the budget these routes leave has room for one prefix:
    /// the only indexes `advance` would want an install to read.
    pub(crate) fn unrouted(
        &self,
        manifest: &PayloadManifest,
        verified: &Self,
        budget: usize,
    ) -> Vec<PayloadSegmentReference> {
        if budget.saturating_sub(self.routed_bytes) < PREFIX_ROUTE_BYTES {
            return Vec::new();
        }
        let fallback: HashMap<Uuid, &PayloadSegmentReference> = self
            .fallback
            .iter()
            .map(|reference| (reference.segment_id, reference))
            .collect();
        manifest
            .segments
            .iter()
            .filter(|reference| {
                !self
                    .indexed_reference(&reference.segment_id)
                    .is_some_and(|(old, _)| old == *reference)
                    && fallback.get(&reference.segment_id) != Some(reference)
                    && !verified.indexed.contains_key(&reference.segment_id)
                    && !verified
                        .fallback_prefix_counts
                        .contains_key(&reference.segment_id)
            })
            .copied()
            .collect()
    }

    /// Moves these routes, built for an earlier catalog, to `manifest` in
    /// place: every route of a segment it no longer names leaves, each segment
    /// it adds is routed from `verified` (or left fallback), and every kept
    /// route stays exactly as it was, so the work follows the segments that
    /// changed. A rebuild of the routes of a 4,096-segment catalog took about
    /// 250 ms of each live spill's install. Budget a dropped route frees is
    /// available to later additions; an addition that does not fit stays
    /// fallback with its prefix count when one is known.
    pub(crate) fn advance(&mut self, manifest: &PayloadManifest, verified: &Self, budget: usize) {
        let named: HashMap<Uuid, &PayloadSegmentReference> = manifest
            .segments
            .iter()
            .map(|reference| (reference.segment_id, reference))
            .collect();
        let current = |reference: &PayloadSegmentReference| {
            named.get(&reference.segment_id) == Some(&reference)
        };
        let dropped: Vec<Uuid> = self
            .indexed
            .iter()
            .filter(|(_, (slot, _))| {
                !self
                    .slots
                    .get(usize::from(*slot))
                    .and_then(Option::as_ref)
                    .is_some_and(current)
            })
            .map(|(segment_id, _)| *segment_id)
            .collect();
        for segment_id in dropped {
            self.unroute(segment_id);
        }
        self.fallback.retain(|reference| current(reference));
        self.fallback_prefix_counts
            .retain(|_, (reference, _)| current(reference));
        let mut fallback: HashMap<Uuid, PayloadSegmentReference> = self
            .fallback
            .iter()
            .map(|reference| (reference.segment_id, *reference))
            .collect();
        for reference in &manifest.segments {
            if self.indexed.contains_key(&reference.segment_id)
                || fallback.contains_key(&reference.segment_id)
            {
                continue;
            }
            let prefixes = verified
                .indexed_reference(&reference.segment_id)
                .filter(|(old, _)| *old == reference)
                .map(|(_, prefixes)| Arc::clone(prefixes));
            let prefix_count = prefixes
                .as_ref()
                .map(|prefixes| prefixes.len())
                .or_else(|| {
                    verified
                        .fallback_prefix_counts
                        .get(&reference.segment_id)
                        .filter(|(old, _)| old == reference)
                        .map(|(_, count)| *count)
                });
            let remaining = budget.saturating_sub(self.routed_bytes);
            match prefixes
                .filter(|prefixes| prefixes.len().saturating_mul(PREFIX_ROUTE_BYTES) <= remaining)
            {
                Some(prefixes) => self.route(*reference, prefixes),
                None => {
                    self.fallback.push(*reference);
                    fallback.insert(reference.segment_id, *reference);
                    if let Some(count) = prefix_count {
                        self.fallback_prefix_counts
                            .insert(reference.segment_id, (*reference, count));
                    }
                }
            }
        }
        self.shrink_sparse_tables();
    }

    fn shrink_sparse_tables(&mut self) {
        if self.indexed.is_empty() {
            self.slots = Vec::new();
            self.free_slots = Vec::new();
            self.indexed = HashMap::new();
            self.prefixes = HashMap::new();
        } else {
            if self.indexed.capacity() > self.indexed.len().saturating_mul(4) {
                self.indexed.shrink_to_fit();
            }
            if self.prefixes.capacity() > self.prefixes.len().saturating_mul(4) {
                self.prefixes.shrink_to_fit();
            }
        }
        if self.fallback.is_empty() {
            self.fallback = Vec::new();
        } else if self.fallback.capacity() > self.fallback.len().saturating_mul(2) {
            self.fallback.shrink_to_fit();
        }
        if self.fallback_prefix_counts.is_empty() {
            self.fallback_prefix_counts = HashMap::new();
        } else if self.fallback_prefix_counts.capacity()
            > self.fallback_prefix_counts.len().saturating_mul(4)
        {
            self.fallback_prefix_counts.shrink_to_fit();
        }
    }

    fn route(&mut self, reference: PayloadSegmentReference, prefixes: Arc<Vec<u16>>) {
        let Some(slot) = self.alloc_slot(reference) else {
            self.fallback.push(reference);
            self.fallback_prefix_counts
                .insert(reference.segment_id, (reference, prefixes.len()));
            return;
        };
        #[cfg(test)]
        route_counters::note_prefix_route_writes(prefixes.len());
        self.routed_bytes += prefixes.len() * PREFIX_ROUTE_BYTES;
        for prefix in prefixes.iter() {
            self.prefixes
                .entry(*prefix)
                .and_modify(|entry| entry.push(slot))
                .or_insert(PrefixSlots::Single(slot));
        }
        self.indexed.insert(reference.segment_id, (slot, prefixes));
    }

    fn unroute(&mut self, segment_id: Uuid) {
        let Some((slot, prefixes)) = self.indexed.remove(&segment_id) else {
            return;
        };
        if let Some(entry) = self.slots.get_mut(usize::from(slot)) {
            *entry = None;
            self.free_slots.push(slot);
        }
        #[cfg(test)]
        route_counters::note_prefix_route_writes(prefixes.len());
        self.routed_bytes -= prefixes.len() * PREFIX_ROUTE_BYTES;
        for prefix in prefixes.iter() {
            let remove_key = self
                .prefixes
                .get_mut(prefix)
                .is_some_and(|routed| routed.remove(slot));
            if remove_key {
                self.prefixes.remove(prefix);
            }
        }
    }

    pub(crate) fn candidates(&self, id: BlockId) -> Vec<PayloadSegmentReference> {
        let prefix = u16::from_be_bytes([id.0[0], id.0[1]]);
        let mut result: Vec<_> = self
            .prefixes
            .get(&prefix)
            .into_iter()
            .flat_map(|entry| entry.as_slice().iter())
            .filter_map(|&slot| self.slots.get(usize::from(slot)).and_then(Option::as_ref))
            .chain(self.fallback.iter())
            .filter(|reference| reference.may_contain(id))
            .copied()
            .collect();
        result.sort_by_key(|reference| reference.segment_id);
        result
    }
}

#[cfg(test)]
pub(crate) mod route_counters {
    use std::cell::Cell;

    thread_local! {
        static PREFIX_ROUTE_WRITES: Cell<u64> = const { Cell::new(0) };
    }

    pub(crate) fn note_prefix_route_writes(writes: usize) {
        PREFIX_ROUTE_WRITES.with(|count| count.set(count.get() + writes as u64));
    }

    /// Prefix routes added or removed on this thread since the last call.
    pub(crate) fn take_prefix_route_writes() -> u64 {
        PREFIX_ROUTE_WRITES.with(|count| count.replace(0))
    }
}
