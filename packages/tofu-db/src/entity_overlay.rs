//! Deferred-application write overlay ("the WAL is the database").
//!
//! With the overlay enabled (`TOFU_DB_WRITE_OVERLAY`), a plain-writes commit
//! no longer applies its mutations to the copy-on-write entity tree on the
//! commit path. Instead the commit records one [`FamilyRecordKind::EntityOverlay`]
//! delta in the transaction envelope — a few hundred bytes instead of dozens
//! of rewritten 4 KiB pages — and installs the delta in this in-memory store.
//! Readers merge tree + overlay through one logical view; a checkpoint-time
//! merge applies the accumulated deltas as a single batch with per-key
//! original commit versions, so the tree's content and OCC versions are
//! exactly what synchronous application would have produced.
//!
//! Correctness rules:
//! * WAL deltas remain authoritative until a root publishes exact replay
//!   coverage, including a prefix within one logical transaction. Skipped
//!   obsolete positions require a newer committed version in the suffix.
//! * Each reader captures its root plus immutable overlay index roots.
//!   Writer pruning cannot change that view or its original OCC versions.
//! * Pending work and resident reader-held bytes have separate accounting.
//! * Structural operations materialize the captured logical view before
//!   extracting a persistent capsule, then retain ordinary OCC fencing.

use std::collections::BTreeMap;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use crate::entity::invalid_data;

/// Sentinel replacing the entry count in compressed overlay deltas. An
/// uncompressed delta's count is bounded by `(payload.len() - 4) / 8`, which
/// can never reach `u32::MAX`.
const COMPRESSED_DELTA_SENTINEL: u32 = u32::MAX;
const COMPRESSED_DELTA_HEADER_BYTES: usize = 8;

thread_local! {
    static DELTA_COMPRESSOR: std::cell::RefCell<Option<zstd::bulk::Compressor<'static>>> =
        const { std::cell::RefCell::new(None) };
    static DELTA_DECOMPRESSOR: std::cell::RefCell<Option<zstd::bulk::Decompressor<'static>>> =
        const { std::cell::RefCell::new(None) };
}

/// Physical filesystem block floor for transient WAL overlay delta
/// compression: below one 4 KiB page, compressing a transient delta saves no
/// filesystem blocks while adding Zstd CPU time under the serialized writer
/// mutex (durable entity pages and history blocks compress independently).
const COMPRESSED_DELTA_MIN_BYTES: usize = 4096;

fn compress_overlay_delta(raw: &[u8]) -> Option<Vec<u8>> {
    if raw.len() < COMPRESSED_DELTA_MIN_BYTES {
        return None;
    }
    let compressed = DELTA_COMPRESSOR.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.is_none() {
            *slot = zstd::bulk::Compressor::new(1).ok();
        }
        slot.as_mut().and_then(|comp| comp.compress(raw).ok())
    })?;
    if COMPRESSED_DELTA_HEADER_BYTES + compressed.len() >= raw.len() {
        return None;
    }
    let mut framed = Vec::with_capacity(COMPRESSED_DELTA_HEADER_BYTES + compressed.len());
    framed.extend_from_slice(&COMPRESSED_DELTA_SENTINEL.to_le_bytes());
    framed.extend_from_slice(&(raw.len() as u32).to_le_bytes());
    framed.extend_from_slice(&compressed);
    Some(framed)
}

fn decompress_overlay_delta(payload: &[u8]) -> io::Result<Vec<u8>> {
    if payload.len() <= COMPRESSED_DELTA_HEADER_BYTES {
        return Err(invalid_data("compressed entity overlay delta is truncated"));
    }
    let len_bytes: [u8; 4] = payload[4..8]
        .try_into()
        .map_err(|_| invalid_data("compressed entity overlay delta length truncated"))?;
    let logical_len = u32::from_le_bytes(len_bytes) as usize;
    if !(4..=crate::transaction::MAX_INLINE_BYTES).contains(&logical_len) {
        return Err(invalid_data(
            "compressed entity overlay delta logical length is outside its bound",
        ));
    }
    let decompressed = DELTA_DECOMPRESSOR
        .with(|cell| {
            let mut slot = cell.borrow_mut();
            if slot.is_none() {
                *slot = zstd::bulk::Decompressor::new().ok();
            }
            match slot.as_mut() {
                Some(decomp) => decomp.decompress(&payload[8..], logical_len),
                None => zstd::bulk::decompress(&payload[8..], logical_len),
            }
        })
        .map_err(|_| invalid_data("compressed entity overlay delta failed to decompress"))?;
    if decompressed.len() != logical_len {
        return Err(invalid_data(
            "compressed entity overlay delta decompressed length mismatch",
        ));
    }
    let magic_bytes: [u8; 4] = decompressed[0..4]
        .try_into()
        .map_err(|_| invalid_data("decompressed entity overlay delta header truncated"))?;
    if u32::from_le_bytes(magic_bytes) == COMPRESSED_DELTA_SENTINEL {
        return Err(invalid_data(
            "compressed entity overlay delta cannot nest compression headers",
        ));
    }
    Ok(decompressed)
}

/// Wire encoding of one committed delta: a count-prefixed sorted run of
/// (key, value-or-tombstone) entries, transparently Zstd-compressed when
/// strictly smaller.
pub(crate) fn encode_overlay_delta(writes: &BTreeMap<Vec<u8>, Option<Vec<u8>>>) -> Vec<u8> {
    let total_bytes = 4usize
        + writes
            .iter()
            .map(|(key, value)| 8 + key.len() + value.as_ref().map_or(0, Vec::len))
            .sum::<usize>();
    finish_overlay_delta(raw_overlay_delta(writes, total_bytes))
}

pub(crate) fn raw_overlay_delta(
    writes: &BTreeMap<Vec<u8>, Option<Vec<u8>>>,
    total_bytes: usize,
) -> Vec<u8> {
    let mut encoded = Vec::with_capacity(total_bytes);
    encoded.extend_from_slice(&(writes.len() as u32).to_le_bytes());
    for (key, value) in writes {
        encoded.extend_from_slice(&(key.len() as u32).to_le_bytes());
        encoded.extend_from_slice(key);
        match value {
            Some(value) => {
                encoded.extend_from_slice(&(value.len() as u32).to_le_bytes());
                encoded.extend_from_slice(value);
            }
            None => encoded.extend_from_slice(&u32::MAX.to_le_bytes()),
        }
    }
    debug_assert_eq!(encoded.len(), total_bytes);
    encoded
}

pub(crate) fn finish_overlay_delta(raw: Vec<u8>) -> Vec<u8> {
    compress_overlay_delta(&raw).unwrap_or(raw)
}

/// Prove that even the compressed delta is too large. False means that
/// we must run the ordinary encoder. This relies on dictionary-free Zstd
/// (RFC 8878 sections 3.1.1 and 4.2), as used by DELTA_COMPRESSOR.
///
/// Every match has length >= 3. If both adjacent byte pairs are new, the
/// middle byte must be a literal, even with overlapping match copies.
/// Collect distinct required literals in input order. A group of n distinct
/// Huffman symbols costs >= n log2(n) bits by the prefix-code inequality.
/// Raw blocks cost more and RLE can only supply one distinct symbol.
///
/// Splitting that group across two codebooks can save at most n bits
/// (one bit per symbol could select the codebook). Each boundary splits
/// at most one group and has a three-byte header, so a group no larger
/// than the header in bits preserves the bound across arbitrary blocks.
pub(crate) fn compressed_delta_exceeds(raw: &[u8], limit: usize) -> bool {
    const BLOCK_HEADER_BYTES: usize = 3;
    const GROUP: usize = BLOCK_HEADER_BYTES * u8::BITS as usize;
    const GROUP_BYTES: usize = GROUP * GROUP.ilog2() as usize / u8::BITS as usize;
    let mut needed = limit / GROUP_BYTES + 1;
    if raw.len() / GROUP < needed {
        return false;
    }
    let mut seen = vec![0u8; usize::from(u16::MAX) + 1];
    let mut previous_new = 0u8;
    let mut symbols = 0u64;
    let mut count = 0usize;
    for pair in raw.windows(2) {
        let index = usize::from(u16::from_le_bytes([pair[0], pair[1]]));
        let fresh = 1 - std::mem::replace(&mut seen[index], 1);
        let literal = previous_new & fresh;
        previous_new = fresh;
        // Bit collisions only discard evidence. Keep the per-byte work
        // branchless except for completing a group.
        let mask = 1u64.wrapping_shl(u32::from(pair[0]));
        count += usize::from(literal & u8::from(symbols & mask == 0));
        symbols |= mask * u64::from(literal);
        if count == GROUP {
            needed -= 1;
            if needed == 0 {
                return true;
            }
            count = 0;
            symbols = 0;
        }
    }
    false
}

pub(crate) fn visit_overlay_delta(
    payload: &[u8],
    visit: impl FnMut(&[u8], Option<&[u8]>) -> io::Result<()>,
) -> io::Result<()> {
    if payload.len() < 4 {
        return Err(invalid_data("entity overlay delta header is truncated"));
    }
    let header_bytes: [u8; 4] = payload[0..4]
        .try_into()
        .map_err(|_| invalid_data("entity overlay delta header is truncated"))?;
    if u32::from_le_bytes(header_bytes) == COMPRESSED_DELTA_SENTINEL {
        let decompressed = decompress_overlay_delta(payload)?;
        return visit_raw_overlay_delta(&decompressed, visit);
    }
    visit_raw_overlay_delta(payload, visit)
}

fn visit_raw_overlay_delta(
    payload: &[u8],
    mut visit: impl FnMut(&[u8], Option<&[u8]>) -> io::Result<()>,
) -> io::Result<()> {
    if payload.len() < 4 {
        return Err(invalid_data("entity overlay delta header is truncated"));
    }
    let count_bytes: [u8; 4] = payload[0..4]
        .try_into()
        .map_err(|_| invalid_data("entity overlay delta header is truncated"))?;
    let count = u32::from_le_bytes(count_bytes) as usize;
    // Every row needs key-length and value-length words before any bytes.
    // Reject impossible counts from the actual payload before iterating.
    if count > (payload.len() - 4) / 8 {
        return Err(invalid_data(
            "entity overlay delta count exceeds its encoded bytes",
        ));
    }
    let mut offset = 4_usize;
    for _ in 0..count {
        let key_len = read_u32(payload, &mut offset)? as usize;
        if key_len > crate::generated_tofudb_ir::MAX_ENTITY_KEY_BYTES + 82 {
            return Err(invalid_data("entity overlay delta key exceeds its bound"));
        }
        let key = take(payload, &mut offset, key_len)?;
        let value_len = read_u32(payload, &mut offset)?;
        let value = if value_len == u32::MAX {
            None
        } else {
            let value_len = value_len as usize;
            if value_len > crate::generated_tofudb_ir::MAX_ENTITY_INLINE_VALUE_BYTES {
                return Err(invalid_data("entity overlay delta value exceeds its bound"));
            }
            Some(take(payload, &mut offset, value_len)?)
        };
        visit(key, value)?;
    }
    if offset != payload.len() {
        return Err(invalid_data("entity overlay delta has trailing bytes"));
    }
    Ok(())
}

pub(crate) fn decode_overlay_delta(
    payload: &[u8],
) -> io::Result<BTreeMap<Vec<u8>, Option<Vec<u8>>>> {
    let mut writes = BTreeMap::new();
    visit_overlay_delta(payload, |key, value| {
        writes.insert(key.to_vec(), value.map(<[u8]>::to_vec));
        Ok(())
    })?;
    Ok(writes)
}

fn read_u32(payload: &[u8], offset: &mut usize) -> io::Result<u32> {
    let bytes: [u8; 4] = payload
        .get(*offset..*offset + 4)
        .ok_or_else(|| invalid_data("entity overlay delta is truncated"))?
        .try_into()
        .map_err(|_| invalid_data("entity overlay delta is truncated"))?;
    *offset += 4;
    Ok(u32::from_le_bytes(bytes))
}

fn take<'a>(payload: &'a [u8], offset: &mut usize, len: usize) -> io::Result<&'a [u8]> {
    let end = offset
        .checked_add(len)
        .ok_or_else(|| invalid_data("entity overlay delta length overflow"))?;
    let slice = payload
        .get(*offset..end)
        .ok_or_else(|| invalid_data("entity overlay delta is truncated"))?;
    *offset = end;
    Ok(slice)
}

/// Durable replay coverage: the consumed prefix is materialized or dominated
/// by a newer committed suffix value for the same key. `key == None` covers
/// the complete commit. Older readers own their original tree/index pair.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct OverlayPosition {
    pub(crate) sequence: u64,
    pub(crate) key: Option<Vec<u8>>,
}

impl OverlayPosition {
    pub(crate) fn covers(&self, sequence: u64, key: &[u8]) -> bool {
        sequence < self.sequence
            || (sequence == self.sequence
                && self.key.as_ref().is_none_or(|last| key <= last.as_slice()))
    }
}

type Delta = BTreeMap<Vec<u8>, Option<Vec<u8>>>;

pub(crate) struct OverlayMergeChunk {
    pub(crate) entries: Vec<(Vec<u8>, Option<Vec<u8>>, u64)>,
    pub(crate) position: OverlayPosition,
    pub(crate) consumed_positions: usize,
    pub(crate) superseded_positions: usize,
}

#[path = "entity_overlay_index.rs"]
mod index;
use index::{Index, Record};

/// The two persistent roots share each payload once. Reader/replica capture
/// clones roots, never the commit backlog; pruning copies only leased paths.
#[derive(Clone, Debug, Default)]
pub(crate) struct EntityOverlay {
    by_commit: Index<true>,
    by_key: Index<false>,
    position: OverlayPosition,
    /// Newest commit sequence whose writes the tree may hold. A merge raises
    /// it to the newest record it consumed, any other root publication to the
    /// position it covers; every write committed after it is still pending
    /// here (`EntityDatabase::validate_overlay_transaction`).
    tree_through: u64,
    last_sequence: u64,
    bytes: usize,
    entries: usize,
    resident: Arc<std::sync::atomic::AtomicUsize>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct EntityOverlayView {
    by_key: Index<false>,
    max_sequence: u64,
}

impl EntityOverlayView {
    fn resolve(&self, key: &[u8], max_sequence: u64) -> Option<&Record> {
        let limit = max_sequence.min(self.max_sequence);
        self.by_key
            .floor(|record| {
                record.key.as_slice() < key
                    || (record.key.as_slice() == key && record.sequence <= limit)
            })
            .filter(|record| record.key.as_slice() == key)
            .map(AsRef::as_ref)
    }

    /// Version-only OCC lookup; tombstones retain their commit version.
    pub(crate) fn resolve_version(&self, key: &[u8], max_sequence: u64) -> Option<u64> {
        self.resolve(key, max_sequence)
            .map(|record| record.sequence)
    }

    /// Pending keys cover overlay phantoms; tree witnesses cover materialized
    /// changes. A newer tombstone is a change even when the key is now absent.
    pub(crate) fn changed_in_range_since(&self, start: &[u8], end: &[u8], sequence: u64) -> bool {
        self.by_key
            .cursor(false, |record| record.key.as_slice() >= start)
            .take_while(|record| record.key.as_slice() < end)
            .any(|record| record.sequence > sequence && record.sequence <= self.max_sequence)
    }

    pub(crate) fn resolve_versioned(
        &self,
        key: &[u8],
        max_sequence: u64,
    ) -> Option<(u64, Option<Vec<u8>>)> {
        let _stage = crate::fsync_stats::StageTimer::new(crate::fsync_stats::STAGE_OVERLAY_POINT);
        self.resolve(key, max_sequence)
            .map(|record| (record.sequence, record.value.clone()))
    }

    pub(crate) fn materialization_batch(&self) -> Vec<(Vec<u8>, Option<Vec<u8>>, u64)> {
        let mut result = Vec::new();
        let mut cursor = self.cursor(&[], None, self.max_sequence, false);
        while let Some(record) = cursor.next_record() {
            result.push((record.key.clone(), record.value.clone(), record.sequence));
        }
        result
    }

    fn cursor<'a>(
        &'a self,
        start: &'a [u8],
        end: Option<&'a [u8]>,
        max_sequence: u64,
        reverse: bool,
    ) -> OverlayCursor<'a> {
        let cursor = self.by_key.cursor(reverse, |record| {
            if reverse {
                end.is_none_or(|end| record.key.as_slice() < end)
            } else {
                record.key.as_slice() >= start
            }
        });
        OverlayCursor {
            cursor: cursor.peekable(),
            start,
            end,
            reverse,
            max_sequence: max_sequence.min(self.max_sequence),
        }
    }

    pub(crate) fn range<'a>(
        &'a self,
        start: &'a [u8],
        end: &'a [u8],
        max_sequence: u64,
        reverse: bool,
    ) -> OverlayCursor<'a> {
        self.cursor(start, Some(end), max_sequence, reverse)
    }
}

pub(crate) struct OverlayCursor<'a> {
    cursor: std::iter::Peekable<index::Cursor<'a>>,
    start: &'a [u8],
    end: Option<&'a [u8]>,
    max_sequence: u64,
    reverse: bool,
}

impl<'a> OverlayCursor<'a> {
    fn next_record(&mut self) -> Option<&'a Record> {
        loop {
            let first = self.cursor.next()?;
            if first.key.as_slice() < self.start
                || self.end.is_some_and(|end| first.key.as_slice() >= end)
            {
                return None;
            }
            let mut visible = (first.sequence <= self.max_sequence).then_some(first.as_ref());
            while self.cursor.peek().is_some_and(|next| next.key == first.key) {
                let Some(next) = self.cursor.next() else {
                    break;
                };
                if next.sequence <= self.max_sequence && (!self.reverse || visible.is_none()) {
                    visible = Some(next.as_ref());
                }
            }
            if visible.is_some() {
                return visible;
            }
        }
    }
}

impl<'a> Iterator for OverlayCursor<'a> {
    type Item = (&'a Vec<u8>, &'a Option<Vec<u8>>);
    fn next(&mut self) -> Option<Self::Item> {
        self.next_record()
            .map(|record| (&record.key, &record.value))
    }
}

impl EntityOverlay {
    pub(crate) fn is_empty(&self) -> bool {
        self.entries == 0
    }
    pub(crate) fn bytes(&self) -> usize {
        self.bytes + self.by_key.node_bytes() + self.by_commit.node_bytes()
    }
    pub(crate) fn entries(&self) -> usize {
        self.entries
    }
    pub(crate) fn resident_bytes(&self) -> usize {
        self.resident.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub(crate) fn view(&self, max_sequence: u64) -> EntityOverlayView {
        let _stage = crate::fsync_stats::StageTimer::new(crate::fsync_stats::STAGE_OVERLAY_VIEW);
        // Production captures the head of this writer or its frozen replica.
        // An explicit historical bound retains only the requested records.
        let by_key = if max_sequence >= self.last_sequence {
            self.by_key.clone()
        } else {
            let mut limited = Index::default();
            for record in self
                .by_commit
                .cursor(false, |_| true)
                .take_while(|record| record.sequence <= max_sequence)
            {
                limited.insert(Arc::clone(record));
            }
            limited
        };
        EntityOverlayView {
            by_key,
            max_sequence,
        }
    }

    pub(crate) fn apply_delta(&mut self, sequence: u64, writes: Delta) {
        assert!(
            sequence > self.last_sequence,
            "non-monotonic overlay commit"
        );
        self.last_sequence = sequence;
        for (key, value) in writes {
            if self.position.covers(sequence, &key) {
                continue;
            }
            let record = Record::new(key, value, sequence, &self.resident);
            self.bytes += record.record_bytes();
            self.entries += 1;
            self.by_commit.insert(Arc::clone(&record));
            self.by_key.insert(record);
        }
    }

    /// Startup replay bulk loader: no reader holds a snapshot older than the
    /// durable head, so only each key's newest committed `(sequence, value)`
    /// after `self.position` can ever be observed or materialized.
    pub(crate) fn apply_replayed_latest(
        &mut self,
        max_sequence: u64,
        latest: impl IntoIterator<Item = (Vec<u8>, (u64, Option<Vec<u8>>))>,
    ) {
        self.last_sequence = self.last_sequence.max(max_sequence);
        for (key, (sequence, value)) in latest {
            if self.position.covers(sequence, &key) {
                continue;
            }
            let record = Record::new(key, value, sequence, &self.resident);
            self.bytes += record.record_bytes();
            self.entries += 1;
            self.by_commit.insert(Arc::clone(&record));
            self.by_key.insert(record);
        }
    }

    pub(crate) fn materialized_position(&self) -> OverlayPosition {
        self.position.clone()
    }

    /// Commit sequence of the newest delta applied.
    pub(crate) fn last_sequence(&self) -> u64 {
        self.last_sequence
    }

    /// Whether a delta committed at or before `sequence` is still pending.
    pub(crate) fn has_pending_through(&self, sequence: u64) -> bool {
        self.by_commit
            .floor(|record| record.sequence <= sequence)
            .is_some()
    }

    pub(crate) fn has_work_after(&self, position: &OverlayPosition) -> bool {
        self.by_commit
            .floor(|_| true)
            .is_some_and(|record| !position.covers(record.sequence, &record.key))
    }

    /// A root now covers `position` and may hold any write committed up to it.
    pub(crate) fn note_merged(&mut self, position: OverlayPosition) {
        self.tree_through = self.tree_through.max(position.sequence);
        self.retire_covered(position);
    }

    /// A merge publication covers `position`: the tree gained exactly the
    /// pending records it consumed, so a write committed after the newest of
    /// them stays pending even when `position` names the merge's own commit.
    pub(crate) fn note_merge_published(&mut self, position: OverlayPosition) {
        let newest = self.retire_covered(position);
        self.tree_through = self.tree_through.max(newest);
    }

    pub(crate) fn tree_through(&self) -> u64 {
        self.tree_through
    }

    /// Drop the records `position` covers; returns the newest one's sequence.
    fn retire_covered(&mut self, position: OverlayPosition) -> u64 {
        // When the prefix covers both roots, release our handles directly.
        // Older readers own their paths and keep their original byte charges.
        if let Some(last) = self.by_commit.floor(|_| true) {
            if position.covers(last.sequence, &last.key) {
                let newest = last.sequence;
                self.by_key = Index::default();
                self.by_commit = Index::default();
                self.entries = 0;
                self.bytes = 0;
                self.position = position;
                return newest;
            }
        }
        let covered: Vec<_> = self
            .by_commit
            .cursor(false, |_| true)
            .take_while(|record| position.covers(record.sequence, &record.key))
            .cloned()
            .collect();
        let newest = covered.last().map_or(0, |record| record.sequence);
        for record in covered {
            self.bytes -= record.record_bytes();
            self.entries -= 1;
            self.by_commit.remove(&record);
            self.by_key.remove(&record);
        }
        self.position = position;
        newest
    }

    /// The whole key span can be considered for an exclusive drain when
    /// even the uncompressed keys and values fit in the carried payload.
    /// The writer still checks the encoded pages before committing.
    pub(crate) fn drain_span(&self, budget: usize) -> Option<(Vec<u8>, Vec<u8>)> {
        if self.bytes - self.entries * Record::FIXED_BYTES > budget {
            return None;
        }
        let first = self.by_key.cursor(false, |_| true).next()?;
        let last = self.by_key.floor(|_| true)?;
        Some((first.key.clone(), last.key.clone()))
    }

    pub(crate) fn complete_chunk(&self) -> OverlayMergeChunk {
        let entries = self.view(self.last_sequence).materialization_batch();
        OverlayMergeChunk {
            position: OverlayPosition {
                sequence: self.last_sequence,
                key: None,
            },
            consumed_positions: self.entries,
            superseded_positions: self.entries - entries.len(),
            entries,
        }
    }

    /// Consume a bounded exact prefix in commit order, writing only versions
    /// not superseded in the committed suffix. Never skip a prefix position,
    /// copy a newer value forward, or change an original logical version.
    pub(crate) fn merge_chunk(
        &self,
        max_entries: usize,
        max_positions: usize,
    ) -> Option<OverlayMergeChunk> {
        if max_entries == 0 || max_positions == 0 {
            return None;
        }
        let mut batch = BTreeMap::new();
        let mut count = 0;
        let mut superseded_positions = 0;
        let mut position = self.position.clone();
        let mut pending = self.by_commit.cursor(false, |_| true).peekable();
        while let Some(record) = pending.next() {
            // A newer committed WAL position for this exact key dominates this
            // value at the current head. Its suffix remains replayable until a
            // later root covers it; old readers retain their original indexes.
            // Do not materialize obsolete values or pull newer values forward.
            let latest = self
                .by_key
                .floor(|next| next.key <= record.key)
                .expect("pending record has a key index entry");
            if latest.sequence > record.sequence {
                superseded_positions += 1;
            } else {
                if batch.len() == max_entries {
                    break;
                }
                batch.insert(&record.key, record);
            }
            count += 1;
            position = OverlayPosition {
                sequence: record.sequence,
                key: pending
                    .peek()
                    .filter(|next| next.sequence == record.sequence)
                    .map(|_| record.key.clone()),
            };
            if count == max_positions {
                break;
            }
        }
        if count == 0 {
            return None;
        }
        Some(OverlayMergeChunk {
            entries: batch
                .into_values()
                .map(|record| (record.key.clone(), record.value.clone(), record.sequence))
                .collect(),
            position,
            consumed_positions: count,
            superseded_positions,
        })
    }
}

/// Soft background-drain threshold in chain positions: one third of the
/// hard commit-path scan trigger (`OVERLAY_MAX_SCAN_ENTRIES` = 12,000 in
/// entity.rs), so the maintenance drain keeps the overlay well below the
/// level reads are sized for, and the hard trigger stays a backstop.
pub(crate) const BACKGROUND_SOFT_ENTRIES: usize = 4_096;

/// What the commit path and the background drain driver
/// (`maintenance.rs::run_overlay_drain`) share. While a driver is alive no
/// commit merges the overlay: a merge reads cold pages, and inside a commit
/// it held the authority mutex while every other command queued behind it
/// (2026-11-11: 44,251 s of the 48,266 s of in-commit merge holds). A commit
/// then only reports the active WAL generation it saw past its merge
/// watermark, and the driver drains that window's backlog off the mutex, in
/// one pass per window. Without a live driver (no maintenance scheduler, or
/// a stopped one) the commit-path backstop merges as before.
#[derive(Default)]
pub(crate) struct OverlayDrainSignal {
    driver_alive: AtomicBool,
    /// One past the newest active-WAL generation a commit saw past the merge
    /// watermark; zero before the first.
    pressure_window: AtomicU64,
    pressure_pass: Mutex<PressurePass>,
    /// Event-driven wakeup callback registered by the maintenance drain driver
    /// so overlay soft-threshold crossings and new WAL pressure windows wake
    /// the driver without idle polling.
    wake_hook: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl std::fmt::Debug for OverlayDrainSignal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OverlayDrainSignal")
            .field("driver_alive", &self.driver_alive)
            .field("pressure_window", &self.pressure_window)
            .field("pressure_pass", &self.pressure_pass)
            .finish()
    }
}

/// The one drain pass a WAL window under pressure owes. It covers the deltas
/// pending when it began (`target`, the newest delta sequence then) and is
/// done once none at or before it remains; deltas a later commit of the same
/// window adds wait for the soft levels or the next window's pass. Chasing
/// every later delta with a near-empty merge rewrote whole page paths per
/// key: page images per event rose from 28.5 to 80 KB and the active WAL
/// grew to 681 MB without rotating (2026-11-12, GATE-PUBLISH-CARRY drill).
#[derive(Debug, Default)]
struct PressurePass {
    served_window: u64,
    /// The window and target of the pass in progress.
    current: Option<(u64, u64)>,
}

impl OverlayDrainSignal {
    pub(crate) fn driver_alive(&self) -> bool {
        self.driver_alive.load(Ordering::Acquire)
    }

    pub(crate) fn set_driver_alive(&self, alive: bool) {
        self.driver_alive.store(alive, Ordering::Release);
    }

    pub(crate) fn set_wake_hook(&self, hook: Option<Arc<dyn Fn() + Send + Sync>>) {
        if let Ok(mut slot) = self.wake_hook.lock() {
            *slot = hook;
        }
    }

    pub(crate) fn notify_drain_needed(&self) {
        let hook = self.wake_hook.lock().ok().and_then(|slot| slot.clone());
        if let Some(wake) = hook {
            wake();
        }
    }

    /// A commit saw the active WAL of `generation` past its merge watermark.
    pub(crate) fn note_wal_pressure(&self, generation: u64) {
        let next = generation.saturating_add(1);
        let prev = self.pressure_window.fetch_max(next, Ordering::AcqRel);
        if prev < next {
            self.notify_drain_needed();
        }
    }

    /// Whether any commit has reported WAL pressure.
    #[cfg(test)]
    pub(crate) fn wal_pressure_reported(&self) -> bool {
        self.pressure_window.load(Ordering::Acquire) != 0
    }

    /// Whether the newest window under pressure still owes its pass over
    /// `overlay`; records the pass's target when it begins and its end.
    fn pressure_pass_owed(&self, overlay: &EntityOverlay) -> bool {
        let window = self.pressure_window.load(Ordering::Acquire);
        let Ok(mut pass) = self.pressure_pass.lock() else {
            return false;
        };
        if window <= pass.served_window {
            return false;
        }
        let target = match pass.current {
            Some((current, target)) if current == window => target,
            // A newer window restarts the pass at the newest delta, which
            // also covers the older pass's target.
            _ => {
                let target = overlay.last_sequence();
                pass.current = Some((window, target));
                target
            }
        };
        if overlay.has_pending_through(target) {
            return true;
        }
        pass.served_window = window;
        pass.current = None;
        false
    }
}

/// Lock-free probe the drain driver consults to decide whether the overlay
/// needs a background drain slice. Entries/bytes reads take only the overlay
/// read lock — never the authority mutex — and the soft thresholds are
/// snapshotted from the configured hard commit-path bounds at daemon startup
/// (`BACKGROUND_SOFT_ENTRIES` for the scan bound, half the byte budget). WAL
/// pressure reported by commits also asks for one drain pass per WAL window
/// (`OverlayDrainSignal`), so the window's rotation covers few unmerged
/// deltas: the work the commit-path backstop did while the WAL sat past its
/// watermark, without chasing each later delta.
pub(crate) struct EntityOverlaySoftTrigger {
    overlay: Arc<RwLock<EntityOverlay>>,
    signal: Arc<OverlayDrainSignal>,
    soft_entries: usize,
    soft_bytes: usize,
}

impl EntityOverlaySoftTrigger {
    pub(crate) fn new(
        overlay: Arc<RwLock<EntityOverlay>>,
        budget_bytes: usize,
        signal: Arc<OverlayDrainSignal>,
    ) -> Self {
        Self {
            overlay,
            signal,
            soft_entries: BACKGROUND_SOFT_ENTRIES,
            soft_bytes: budget_bytes / 2,
        }
    }

    pub(crate) fn signal(&self) -> &OverlayDrainSignal {
        &self.signal
    }

    /// Whether entries or bytes crossed their soft thresholds, or the newest
    /// WAL window under pressure still owes its pass.
    pub(crate) fn needs_drain(&self) -> bool {
        let Ok(overlay) = self.overlay.read() else {
            return false;
        };
        overlay.entries() >= self.soft_entries
            || overlay.bytes() >= self.soft_bytes
            || self.signal.pressure_pass_owed(&overlay)
    }

    /// Whether nothing asks for a drain slice.
    pub(crate) fn below_soft_thresholds(&self) -> bool {
        !self.needs_drain()
    }
}

#[cfg(test)]
pub(crate) fn take_compressor_for_test() -> bool {
    DELTA_COMPRESSOR.with(|cell| cell.take().is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literal_bound_cannot_bypass_a_delta_that_fits() {
        let page = crate::generated_tofudb_ir::ENTITY_PAGE_TARGET_BYTES;
        let mut noise = vec![0; crate::transaction::MAX_INLINE_BYTES];
        blake3::Hasher::new().finalize_xof().fill(&mut noise);
        assert!(compressed_delta_exceeds(&noise, page));
        assert!(!compressed_delta_exceeds(&vec![0; noise.len()], page));
        // Include multiple Zstd blocks, short overlapping matches, RLE
        // runs, repeated prefixes, and the delta's exact encoded length.
        for len in [page - 1, page, page + 1, page * 4, noise.len()] {
            for period in [1, 2, 3, 255, page, page * 2, len] {
                let raw: Vec<u8> = (0..len).map(|i| noise[i % period]).collect();
                let encoded = finish_overlay_delta(raw.clone());
                assert!(!compressed_delta_exceeds(&raw, encoded.len()));
                if compressed_delta_exceeds(&raw, page) {
                    assert!(encoded.len() > page);
                }
            }
        }
    }

    #[test]
    fn merge_batches_coalesce_repeated_keys_without_skipping_prefix_positions() {
        let mut overlay = EntityOverlay::default();
        for sequence in 1..=2 {
            overlay.apply_delta(
                sequence,
                [
                    (b"a".to_vec(), Some(vec![sequence as u8])),
                    (b"b".to_vec(), Some(vec![sequence as u8])),
                ]
                .into(),
            );
        }
        overlay.apply_delta(3, [(b"c".to_vec(), Some(vec![3]))].into());
        let pinned = overlay.view(1);
        let batch = overlay.merge_chunk(2, 100).unwrap();
        assert_eq!(
            batch.entries,
            vec![
                (b"a".to_vec(), Some(vec![2]), 2),
                (b"b".to_vec(), Some(vec![2]), 2)
            ]
        );
        assert_eq!(batch.consumed_positions, 4);
        assert_eq!(
            batch.position,
            OverlayPosition {
                sequence: 2,
                key: None
            }
        );
        overlay.note_merged(batch.position);
        assert_eq!(overlay.entries(), 1);
        assert_eq!(pinned.resolve_versioned(b"a", 1), Some((1, Some(vec![1]))));
        assert_eq!(
            overlay.view(3).resolve_versioned(b"c", 3),
            Some((3, Some(vec![3])))
        );
    }

    #[test]
    fn merge_scan_budget_cuts_exactly_inside_a_repeated_commit() {
        let mut overlay = EntityOverlay::default();
        for sequence in 1..=2 {
            overlay.apply_delta(
                sequence,
                [
                    (b"a".to_vec(), Some(vec![sequence as u8])),
                    (b"b".to_vec(), Some(vec![sequence as u8])),
                ]
                .into(),
            );
        }
        let batch = overlay.merge_chunk(2, 3).unwrap();
        assert_eq!(batch.consumed_positions, 3);
        assert_eq!(batch.entries, vec![(b"a".to_vec(), Some(vec![2]), 2)]);
        assert_eq!(
            batch.position,
            OverlayPosition {
                sequence: 2,
                key: Some(b"a".to_vec())
            }
        );
        overlay.note_merged(batch.position);
        assert_eq!(overlay.entries(), 1);
        assert_eq!(
            overlay.merge_chunk(2, 3).unwrap().entries,
            vec![(b"b".to_vec(), Some(vec![2]), 2)]
        );
        assert!(overlay.merge_chunk(0, 3).is_none());
        assert!(overlay.merge_chunk(2, 0).is_none());
    }

    #[test]
    fn repeated_single_key_history_cannot_exceed_the_scan_budget() {
        let mut overlay = EntityOverlay::default();
        for sequence in 1..=100 {
            overlay.apply_delta(
                sequence,
                [(
                    b"a".to_vec(),
                    if sequence % 2 == 0 {
                        None
                    } else {
                        Some(vec![sequence as u8; 1024])
                    },
                )]
                .into(),
            );
        }
        let batch = overlay.merge_chunk(64, 17).unwrap();
        assert_eq!(batch.consumed_positions, 17);
        assert!(batch.entries.is_empty());
        assert_eq!(batch.superseded_positions, 17);
        overlay.note_merged(batch.position);
        assert_eq!(overlay.entries(), 83);
    }

    #[test]
    fn delta_codec_round_trips_and_rejects_garbage() {
        let mut writes = BTreeMap::new();
        writes.insert(b"a".to_vec(), Some(b"1".to_vec()));
        writes.insert(b"b".to_vec(), None);
        writes.insert(b"c".to_vec(), Some(vec![7; 128]));
        let encoded = encode_overlay_delta(&writes);
        assert_eq!(decode_overlay_delta(&encoded).unwrap(), writes);
        assert!(decode_overlay_delta(&encoded[..encoded.len() - 1]).is_err());
        assert!(decode_overlay_delta(&[]).is_err());
        let mut trailing = encoded.clone();
        trailing.push(0);
        assert!(decode_overlay_delta(&trailing).is_err());
    }

    #[test]
    fn resolve_honours_snapshot_sequences() {
        let mut overlay = EntityOverlay::default();
        let mut first = BTreeMap::new();
        first.insert(b"k".to_vec(), Some(b"v1".to_vec()));
        overlay.apply_delta(3, first);
        let mut second = BTreeMap::new();
        second.insert(b"k".to_vec(), Some(b"v2".to_vec()));
        second.insert(b"x".to_vec(), None);
        overlay.apply_delta(5, second);
        assert_eq!(overlay.view(100).resolve_versioned(b"k", 2), None);
        assert_eq!(
            overlay.view(100).resolve_versioned(b"k", 3),
            Some((3, Some(b"v1".to_vec())))
        );
        assert_eq!(
            overlay.view(100).resolve_versioned(b"k", 5),
            Some((5, Some(b"v2".to_vec())))
        );
        assert_eq!(
            overlay.view(100).resolve_versioned(b"k", 100),
            Some((5, Some(b"v2".to_vec())))
        );
        assert_eq!(overlay.view(100).resolve_versioned(b"x", 4), None);
        assert_eq!(
            overlay.view(100).resolve_versioned(b"x", 5),
            Some((5, None))
        );
        assert_eq!(overlay.view(100).resolve_versioned(b"absent", 100), None);
    }

    #[test]
    fn cursors_borrow_values_and_resolve_versions_in_both_directions() {
        let mut overlay = EntityOverlay::default();
        overlay.apply_delta(
            1,
            [
                (b"a".to_vec(), Some(vec![7; 1024])),
                (b"b".to_vec(), Some(vec![8; 1024])),
            ]
            .into(),
        );
        overlay.apply_delta(
            2,
            [(b"a".to_vec(), None), (b"c".to_vec(), Some(vec![9; 1024]))].into(),
        );
        let view = overlay.view(2);
        let forward: Vec<_> = view.range(b"a", b"z", 2, false).collect();
        let reverse: Vec<_> = view.range(b"a", b"z", 2, true).collect();
        assert_eq!(forward[0].1, &None);
        assert_eq!(forward.iter().rev().copied().collect::<Vec<_>>(), reverse);
        assert!(std::ptr::eq(
            forward[1].1,
            &view.resolve(b"b", 2).unwrap().value
        ));
        assert_eq!(view.range(b"a", b"z", 1, false).count(), 2);
        overlay.note_merged(OverlayPosition {
            sequence: 1,
            key: Some(b"a".to_vec()),
        });
        let pending = overlay.view(2);
        assert_eq!(pending.range(b"a", b"z", 1, false).count(), 1);
        assert_eq!(view.range(b"a", b"z", 1, false).count(), 2);
    }

    #[test]
    fn prune_retains_pre_merge_views_until_pins_advance() {
        let mut overlay = EntityOverlay::default();
        for sequence in 1..=4 {
            let mut writes = BTreeMap::new();
            writes.insert(
                format!("k{sequence}").into_bytes(),
                Some(vec![sequence as u8]),
            );
            overlay.apply_delta(sequence, writes);
        }
        let before = overlay.view(2);
        let resident = overlay.resident_bytes();
        overlay.note_merged(OverlayPosition {
            sequence: 3,
            key: None,
        });
        assert_eq!(before.resolve_versioned(b"k1", 2), Some((1, Some(vec![1]))));
        assert_eq!(overlay.view(4).resolve_versioned(b"k1", 4), None);
        assert_eq!(overlay.entries(), 1);
        assert!(overlay.resident_bytes() > overlay.bytes());
        assert!(overlay.resident_bytes() < resident);
        drop(before);
        assert_eq!(overlay.resident_bytes(), overlay.bytes());
        assert_eq!(
            overlay.merge_chunk(1, 1).unwrap().entries,
            vec![(b"k4".to_vec(), Some(vec![4]), 4)]
        );
    }

    #[test]
    fn indexed_views_match_history_oracle_across_partial_merges_and_old_bounds() {
        type History = BTreeMap<(u64, Vec<u8>), Option<Vec<u8>>>;
        fn verify(view: &EntityOverlayView, history: &History, maximum: u64) {
            let mut expected = BTreeMap::new();
            for ((sequence, key), value) in history {
                if *sequence <= maximum {
                    expected.insert(key.clone(), (*sequence, value.clone()));
                }
            }
            for key in 0..65u16 {
                let key = key.to_be_bytes();
                assert_eq!(
                    view.resolve_versioned(&key, maximum),
                    expected.get(key.as_slice()).cloned()
                );
                assert_eq!(
                    view.resolve_version(&key, maximum),
                    expected.get(key.as_slice()).map(|row| row.0)
                );
            }
            for (start, end) in [(0u16, 65u16), (17, 32), (32, 33), (63, 64)] {
                let start = start.to_be_bytes();
                let end = end.to_be_bytes();
                let expected_rows: Vec<_> = expected
                    .range(start.to_vec()..end.to_vec())
                    .map(|(key, (_, value))| (key.clone(), value.clone()))
                    .collect();
                for reverse in [false, true] {
                    let actual: Vec<_> = view
                        .range(&start, &end, maximum, reverse)
                        .map(|(key, value)| (key.clone(), value.clone()))
                        .collect();
                    let mut rows = expected_rows.clone();
                    if reverse {
                        rows.reverse();
                    }
                    assert_eq!(actual, rows);
                }
                let since = maximum.saturating_sub(7);
                assert_eq!(
                    view.changed_in_range_since(&start, &end, since),
                    history.iter().any(|((sequence, key), _)| *sequence > since
                        && *sequence <= view.max_sequence
                        && key.as_slice() >= start.as_slice()
                        && key.as_slice() < end.as_slice())
                );
            }
        }
        let mut overlay = EntityOverlay::default();
        let mut history = History::new();
        let mut pinned = Vec::new();
        let mut random = 92191u64;
        for sequence in 1..=240u64 {
            let mut writes = BTreeMap::new();
            for _ in 0..(sequence % 9) {
                random ^= random << 13;
                random ^= random >> 7;
                random ^= random << 17;
                let key = ((random % 64) as u16).to_be_bytes().to_vec();
                let value = (!random.is_multiple_of(3)).then(|| sequence.to_le_bytes().to_vec());
                writes.insert(key, value);
            }
            for (key, value) in &writes {
                history.insert((sequence, key.clone()), value.clone());
            }
            overlay.apply_delta(sequence, writes);
            let view = overlay.view(sequence);
            verify(&view, &history, sequence);
            verify(&view, &history, sequence.saturating_sub(13));
            if sequence % 17 == 0 {
                pinned.push((view, history.clone(), sequence));
            }
            if sequence % 3 == 0 {
                if let Some(chunk) = overlay.merge_chunk(1 + (sequence as usize % 13), 17) {
                    assert!(chunk.consumed_positions <= 17);
                    let mut expected_batch = BTreeMap::new();
                    let mut consumed = 0;
                    let latest: BTreeMap<_, _> = history
                        .keys()
                        .map(|(sequence, key)| (key.clone(), *sequence))
                        .collect();
                    history.retain(|(sequence, key), value| {
                        if !chunk.position.covers(*sequence, key) {
                            return true;
                        }
                        if latest.get(key) == Some(sequence) {
                            expected_batch.insert(key.clone(), (value.clone(), *sequence));
                        }
                        consumed += 1;
                        false
                    });
                    assert_eq!(chunk.consumed_positions, consumed);
                    assert_eq!(
                        chunk.entries,
                        expected_batch
                            .into_iter()
                            .map(|(key, (value, sequence))| (key, value, sequence))
                            .collect::<Vec<_>>()
                    );
                    overlay.note_merged(chunk.position);
                }
                verify(&overlay.view(sequence), &history, sequence);
                for (view, history, maximum) in &pinned {
                    verify(view, history, *maximum);
                }
            }
        }
        overlay.note_merged(OverlayPosition {
            sequence: 240,
            key: None,
        });
        assert_eq!(overlay.bytes(), 0);
        assert!(overlay.resident_bytes() > 0);
        drop(pinned);
        assert_eq!(overlay.resident_bytes(), 0);
    }

    #[test]
    fn replayed_latest_deduplicates_overwrites_and_preserves_occ_versions() {
        let mut live = EntityOverlay::default();
        let mut latest = std::collections::HashMap::new();
        for sequence in 1..=20u64 {
            let mut writes = BTreeMap::new();
            let hot = b"hot".to_vec();
            let hot_val = (sequence % 3 != 0).then(|| sequence.to_le_bytes().to_vec());
            writes.insert(hot.clone(), hot_val.clone());
            let unique = format!("k/{sequence:02}").into_bytes();
            let unique_val = Some(vec![sequence as u8]);
            writes.insert(unique.clone(), unique_val.clone());
            live.apply_delta(sequence, writes);
            latest.insert(hot, (sequence, hot_val));
            latest.insert(unique, (sequence, unique_val));
        }
        let mut replayed = EntityOverlay::default();
        replayed.apply_replayed_latest(20, latest);
        assert_eq!(replayed.entries(), 21);
        assert_eq!(replayed.last_sequence(), 20);
        let live_view = live.view(20);
        let replayed_view = replayed.view(20);
        assert_eq!(
            replayed_view.resolve_versioned(b"hot", 20),
            live_view.resolve_versioned(b"hot", 20)
        );
        for sequence in 1..=20u64 {
            let key = format!("k/{sequence:02}").into_bytes();
            assert_eq!(
                replayed_view.resolve_versioned(&key, 20),
                live_view.resolve_versioned(&key, 20)
            );
        }
        let mut next = BTreeMap::new();
        next.insert(b"hot".to_vec(), Some(b"after-reopen".to_vec()));
        replayed.apply_delta(21, next);
        assert_eq!(
            replayed.view(21).resolve_versioned(b"hot", 21),
            Some((21, Some(b"after-reopen".to_vec())))
        );
    }

    #[test]
    fn compressed_overlay_delta_shrinks_and_rejects_truncation_trailing_and_forged_len() {
        let mut small = BTreeMap::new();
        small.insert(b"tenant/7/owner/11/small".to_vec(), Some(vec![b'a'; 256]));
        let small_encoded = encode_overlay_delta(&small);
        assert_ne!(
            u32::from_le_bytes(small_encoded[0..4].try_into().unwrap()),
            COMPRESSED_DELTA_SENTINEL
        );
        assert_eq!(decode_overlay_delta(&small_encoded).unwrap(), small);

        let mut writes = BTreeMap::new();
        for index in 0..24u32 {
            writes.insert(
                format!("tenant/7/owner/11/turn/conv-0001/turn-{index:04}").into_bytes(),
                Some(
                    format!(
                        "{{\"role\":\"assistant\",\"status\":\"completed\",\"content\":\"repeated payload {index} {}\"}}",
                        "abcdefgh".repeat(16)
                    )
                    .into_bytes(),
                ),
            );
        }
        writes.insert(b"tenant/7/owner/11/dirty/conv-0001".to_vec(), None);
        let encoded = encode_overlay_delta(&writes);
        assert_eq!(
            u32::from_le_bytes(encoded[0..4].try_into().unwrap()),
            COMPRESSED_DELTA_SENTINEL
        );
        let logical_len = u32::from_le_bytes(encoded[4..8].try_into().unwrap()) as usize;
        assert!(
            encoded.len() * 3 < logical_len,
            "expected >=3x compression (encoded={}, logical={})",
            encoded.len(),
            logical_len
        );
        assert_eq!(decode_overlay_delta(&encoded).unwrap(), writes);
        assert!(decode_overlay_delta(&encoded[..encoded.len() - 1]).is_err());
        let mut trailing = encoded.clone();
        trailing.push(0);
        assert!(decode_overlay_delta(&trailing).is_err());
        let mut forged = encoded.clone();
        forged[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(decode_overlay_delta(&forged).is_err());
    }
}
