//! One physical walk for owned reads, streaming views and OCC validation.
use super::*;
use std::ops::ControlFlow;

type RowVisitor<'a> = dyn FnMut(&[u8], u64, &[u8]) -> io::Result<ControlFlow<()>> + 'a;

/// Byte ordering for a streaming namespace scan.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScanDirection {
    Forward,
    Reverse,
}

/// Only transactions and structural scans collect leaf IDs. A read-only
/// walk can cross any number of dead leaves without retaining a vector.
struct ScanTrace<'a> {
    leaves: Option<&'a mut Vec<BlockId>>,
    dead: &'a mut u32,
    stream: Option<(&'a EntityDatabase, &'a mut StreamLeaves)>,
}

struct StreamLeaves {
    blocks: Arc<crate::block::BlockStore>,
    parent: Option<BlockId>,
    batch: crate::block::HistoryBatch,
}

impl ScanTrace<'_> {
    fn record(&mut self, id: BlockId) -> io::Result<()> {
        if let Some(leaves) = &mut self.leaves {
            leaves
                .try_reserve(1)
                .map_err(crate::resource_exhaustion::reservation_error)?;
            leaves.push(id);
        }
        Ok(())
    }
}

impl Tree<'_> {
    pub(crate) fn scan(
        &self,
        root: Option<BlockId>,
        start: &[u8],
        end: &[u8],
        limit: usize,
        dead_leaves: &mut u32,
    ) -> io::Result<ScanResult> {
        self.scan_ordered(root, start, end, limit, dead_leaves, ScanDirection::Forward)
    }

    pub(crate) fn scan_reverse(
        &self,
        root: Option<BlockId>,
        start: &[u8],
        end: &[u8],
        limit: usize,
        dead_leaves: &mut u32,
    ) -> io::Result<ScanResult> {
        self.scan_ordered(root, start, end, limit, dead_leaves, ScanDirection::Reverse)
    }

    fn scan_ordered(
        &self,
        root: Option<BlockId>,
        start: &[u8],
        end: &[u8],
        limit: usize,
        dead_leaves: &mut u32,
        direction: ScanDirection,
    ) -> io::Result<ScanResult> {
        if start >= end || limit == 0 {
            return Err(invalid_input("invalid or unbounded entity range"));
        }
        let mut rows = Vec::new();
        let mut leaves = Vec::new();
        if let Some(root) = root {
            rows = self.scan_root(
                root,
                start,
                end,
                limit,
                &mut ScanTrace {
                    leaves: Some(&mut leaves),
                    dead: dead_leaves,
                    stream: None,
                },
                0,
                direction == ScanDirection::Reverse,
            )?;
        }
        Ok((rows, leaves))
    }

    fn scan_root(
        &self,
        root: BlockId,
        start: &[u8],
        end: &[u8],
        limit: usize,
        trace: &mut ScanTrace<'_>,
        directory_depth: usize,
        reverse: bool,
    ) -> io::Result<Vec<(Vec<u8>, EntityValue)>> {
        let mut rows = Vec::new();
        self.visit_root(
            root,
            start,
            end,
            limit,
            trace,
            directory_depth,
            reverse,
            &mut |k, version, v| {
                rows.push((
                    k.to_vec(),
                    EntityValue {
                        version,
                        value: Some(v.to_vec()),
                    },
                ));
                Ok(ControlFlow::Continue(()))
            },
        )?;
        Ok(rows)
    }

    pub(super) fn witnessed_leaves(
        &self,
        root: Option<BlockId>,
        witness: &RangeWitness,
    ) -> io::Result<Vec<BlockId>> {
        let mut leaves = Vec::new();
        if let Some(root) = root {
            self.visit_root(
                root,
                &witness.start,
                &witness.end,
                witness.scan_limit,
                &mut ScanTrace {
                    leaves: Some(&mut leaves),
                    dead: &mut 0,
                    stream: None,
                },
                0,
                witness.reverse,
                &mut |_, _, _| Ok(ControlFlow::Continue(())),
            )?;
        }
        Ok(leaves)
    }

    /// A directory with overlapping base and mounted rows needs its own
    /// precedence merge. Ordinary trees lend slices from one decoded leaf.
    fn visit_root(
        &self,
        root: BlockId,
        start: &[u8],
        end: &[u8],
        limit: usize,
        trace: &mut ScanTrace<'_>,
        directory_depth: usize,
        reverse: bool,
        visit: &mut RowVisitor<'_>,
    ) -> io::Result<()> {
        if directory_depth > MAX_TREE_DEPTH {
            return Err(invalid_data("entity root directory exceeds maximum depth"));
        }
        let node = self.load_node(root)?;
        match &*node {
            RootNode::Page(page) => {
                let mut remaining = limit;
                self.visit_page(
                    root,
                    page,
                    start,
                    end,
                    &mut remaining,
                    trace,
                    0,
                    reverse,
                    visit,
                )
            }
            RootNode::Directory(directory) => {
                trace.record(root)?;
                if directory.mounts.is_empty() {
                    if let Some(base_root) = directory.base_root {
                        self.visit_root(
                            base_root,
                            start,
                            end,
                            limit,
                            trace,
                            directory_depth + 1,
                            reverse,
                            visit,
                        )?;
                    }
                    return Ok(());
                }
                trace.stream = None;
                let mut visible = BTreeMap::new();
                if let Some(base_root) = directory.base_root {
                    for (key, value) in self.scan_root(
                        base_root,
                        start,
                        end,
                        limit,
                        trace,
                        directory_depth + 1,
                        reverse,
                    )? {
                        visible.insert(key, value);
                    }
                }
                let mounts: Box<dyn Iterator<Item = &RangeMount>> = if reverse {
                    Box::new(directory.mounts.iter().rev())
                } else {
                    Box::new(directory.mounts.iter())
                };
                for mount in mounts {
                    // Limit-aware early exit (2026-09-22 retention deadlock):
                    // mounts are stored in ascending, non-overlapping order
                    // (RootDirectory::validate), and the merge answer is the
                    // best `limit` keys of the union. Once the window is
                    // full, a source whose whole range lies at or beyond the
                    // window's current cut cannot displace any observable
                    // row, and neither can any later source in the same
                    // iteration order — scanning it would only grow the
                    // witness despite lying outside the requested window,
                    // which deadlocked bounded retention prunes against a
                    // large mounted backlog. Equality is safe: a key equal
                    // to the cut is the cut row's own duplicate, which
                    // base_overrides / non-overlap already settle, and a
                    // scan that returns fewer than `limit` rows never exits
                    // early, so range-exhaustion proofs keep their full
                    // witness. The traversal decision depends only on
                    // content visible to both the recording and the
                    // commit-time verification scan, so witness comparison
                    // stays deterministic; a change beyond the observed
                    // window cannot alter the top-`limit` answer.
                    if visible.len() >= limit {
                        let beyond = if reverse {
                            visible
                                .keys()
                                .next()
                                .is_some_and(|cut| mount.end.as_slice() <= cut.as_slice())
                        } else {
                            visible
                                .keys()
                                .next_back()
                                .is_some_and(|cut| mount.start.as_slice() >= cut.as_slice())
                        };
                        if beyond {
                            break;
                        }
                    }
                    let mount_start = start.max(mount.start.as_slice());
                    let mount_end = end.min(mount.end.as_slice());
                    if mount_start >= mount_end {
                        continue;
                    }
                    // A base tombstone masks a mounted row without filling a
                    // result slot. Continue past masked windows until we have
                    // crossed the visible cut or exhausted this mount.
                    let mut low = mount_start.to_vec();
                    let mut high = mount_end.to_vec();
                    let mut window = limit;
                    while low < high {
                        let rows = self.scan_root(
                            mount.root,
                            &low,
                            &high,
                            window,
                            trace,
                            directory_depth + 1,
                            reverse,
                        )?;
                        let next = rows
                            .last()
                            .filter(|_| rows.len() == window)
                            .map(|(key, _)| key.clone());
                        for (key, value) in rows {
                            let base_overrides = if let Some(base_root) = directory.base_root {
                                self.get_root(base_root, &key, directory_depth + 1)?
                                    .is_some()
                            } else {
                                false
                            };
                            if !base_overrides {
                                visible.insert(key, value);
                            }
                        }
                        while visible.len() > limit {
                            if reverse {
                                visible.pop_first();
                            } else {
                                visible.pop_last();
                            }
                        }
                        let Some(mut next) = next else { break };
                        if visible.len() == limit {
                            let crossed = if reverse {
                                visible
                                    .first_key_value()
                                    .is_some_and(|(cut, _)| &next <= cut)
                            } else {
                                visible
                                    .last_key_value()
                                    .is_some_and(|(cut, _)| &next >= cut)
                            };
                            if crossed {
                                break;
                            }
                        }
                        if reverse {
                            high = next;
                        } else {
                            next.push(0);
                            low = next;
                        }
                        window = MAX_ENTITY_RANGE_ROWS;
                    }
                }
                let iterator: Box<dyn Iterator<Item = (Vec<u8>, EntityValue)>> = if reverse {
                    Box::new(visible.into_iter().rev())
                } else {
                    Box::new(visible.into_iter())
                };
                for (key, row) in iterator.take(limit) {
                    if let Some(value) = row.value {
                        if visit(&key, row.version, &value)?.is_break() {
                            break;
                        }
                    }
                }
                Ok(())
            }
        }
    }

    fn visit_page(
        &self,
        id: BlockId,
        page: &Page,
        start: &[u8],
        end: &[u8],
        remaining: &mut usize,
        trace: &mut ScanTrace<'_>,
        depth: usize,
        reverse: bool,
        visit: &mut RowVisitor<'_>,
    ) -> io::Result<()> {
        if depth > MAX_TREE_DEPTH {
            return Err(invalid_data("entity tree exceeds maximum depth"));
        }
        match page {
            Page::Leaf(leaf) => {
                trace.record(id)?;
                let (lo, hi) = leaf.range_bounds(start, end);
                let mut dead = lo != hi;
                for offset in 0..hi - lo {
                    let index = if reverse {
                        hi - 1 - offset
                    } else {
                        lo + offset
                    };
                    if let Some(value) = leaf.value_at(index) {
                        dead = false;
                        *remaining -= 1;
                        if visit(leaf.key_at(index), leaf.version_at(index), value)?.is_break() {
                            *remaining = 0;
                        }
                        if *remaining == 0 {
                            break;
                        }
                    }
                }
                if dead {
                    *trace.dead = trace.dead.saturating_add(1);
                }
            }
            Page::Internal(internal) => {
                let (lo, hi) = internal.overlap_range(start, end);
                for offset in 0..hi - lo {
                    let index = if reverse {
                        hi - 1 - offset
                    } else {
                        lo + offset
                    };
                    let child = internal.block_id_at(index);
                    // Keep the first leaf and all bounded or mounted walks
                    // strictly demand-driven. Only a continuing cold stream
                    // can reuse the frame currently serving a sibling.
                    let node = match &mut trace.stream {
                        Some((db, stream)) if internal.level == 1 && offset > 0 => self
                            .load_node_from(child, &mut None, || {
                                db.require_usable_authority()?;
                                if stream.parent != Some(id) {
                                    let range = if reverse { lo..index + 1 } else { index..hi };
                                    let cold: Vec<_> = {
                                        let cache = self.page_cache.and_then(|c| c.read().ok());
                                        range
                                            .map(|i| internal.block_id_at(i))
                                            .filter(|id| {
                                                cache
                                                    .as_ref()
                                                    .is_none_or(|c| !c.entries.contains_key(id))
                                            })
                                            .collect()
                                    };
                                    stream.batch = stream.blocks.history_batch(cold);
                                    stream.parent = Some(id);
                                }
                                stream.blocks.get_shared_scan(child, &stream.batch)
                            })?,
                        _ => self.load_node(child)?,
                    };
                    let RootNode::Page(child_page) = &*node else {
                        return Err(invalid_data("entity page magic mismatch"));
                    };
                    self.visit_page(
                        child,
                        child_page,
                        start,
                        end,
                        remaining,
                        trace,
                        depth + 1,
                        reverse,
                        visit,
                    )?;
                    if *remaining == 0 {
                        break;
                    }
                }
            }
        }
        Ok(())
    }
}

/// A pinned, owner-scoped snapshot that cannot be committed. It holds the
/// original overlay and root across later commits. Drop it to release the pin.
pub struct EntityReadSnapshot(EntityTransaction);

impl EntityDatabase {
    /// Capture a read-only view without retaining per-key values or OCC witnesses.
    /// Buffered writers return `WouldBlock` until their current WAL prefix
    /// reaches the configured acknowledgement boundary.
    pub fn begin_read(&self, tenant_id: u64, owner_user_id: u64) -> io::Result<EntityReadSnapshot> {
        let tx = self.begin(tenant_id, owner_user_id)?;
        if let EntityPersona::Writer(engine) = &self.persona {
            if let Some(barrier) = engine.wal_barrier() {
                if !barrier.acknowledges(&barrier.witness(engine.wal_len())?) {
                    return Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "entity snapshot awaits WAL acknowledgement",
                    ));
                }
            }
        }
        Ok(EntityReadSnapshot(tx))
    }
}

impl EntityReadSnapshot {
    /// Return one owned value from the pinned database instance.
    pub fn get(&self, db: &EntityDatabase, key: &EntityKey) -> io::Result<Option<Vec<u8>>> {
        db.require_usable_authority()?;
        db.ensure_transaction_instance(&self.0)?;
        ensure_scope(&self.0, key)?;
        crate::request_profile::work(crate::request_profile::Work::EntityGet, 1);
        Ok(db
            .resolve_point(&self.0, key)?
            .and_then(|entity| entity.value))
    }

    /// Visit raw keys and values from a single namespace in byte order. An
    /// empty prefix covers the namespace. Break stops successfully. Earlier
    /// callbacks may already have run when an I/O or visitor error is returned.
    pub fn scan_prefix(
        &self,
        db: &EntityDatabase,
        namespace: &str,
        prefix: &[u8],
        direction: ScanDirection,
        mut visit: impl FnMut(&[u8], &[u8]) -> io::Result<ControlFlow<()>>,
    ) -> io::Result<()> {
        let tx = &self.0;
        db.require_usable_authority()?;
        db.ensure_transaction_instance(tx)?;
        let (start, end) =
            EntityKey::prefix_range(tx.tenant_id, tx.owner_user_id, namespace, prefix)?;
        let header = start.encoded().len() - prefix.len();
        db.walk_visible(
            tx.snapshot,
            &tx.overlay_view,
            &tx.writes,
            &start,
            &end,
            direction == ScanDirection::Reverse,
            None,
            |_| Ok(()),
            |key, value| visit(&key[header..], value),
        )
    }
}

fn ordered_cmp(left: &[u8], right: &[u8], reverse: bool) -> std::cmp::Ordering {
    if reverse {
        right.cmp(left)
    } else {
        left.cmp(right)
    }
}

/// Merge two borrowed sorted sources. A staged write supersedes the
/// corresponding overlay entry, including when either is a deletion.
fn pending_rows<'a>(
    view: &'a EntityOverlayView,
    sequence: u64,
    writes: &'a BTreeMap<Vec<u8>, Option<Vec<u8>>>,
    start: &'a [u8],
    end: &'a [u8],
    reverse: bool,
) -> impl Iterator<Item = (&'a [u8], Option<&'a [u8]>)> {
    use std::ops::Bound::{Excluded, Included};
    let mut overlay = view.range(start, end, sequence, reverse).peekable();
    let mut staged = writes.range::<[u8], _>((Included(start), Excluded(end)));
    let mut staged = std::iter::from_fn(move || {
        if reverse {
            staged.next_back()
        } else {
            staged.next()
        }
    })
    .peekable();
    std::iter::from_fn(move || {
        let row = match (overlay.peek(), staged.peek()) {
            (Some((a, _)), Some((b, _))) => match ordered_cmp(a, b, reverse) {
                std::cmp::Ordering::Less => overlay.next(),
                std::cmp::Ordering::Greater => staged.next(),
                std::cmp::Ordering::Equal => {
                    overlay.next();
                    staged.next()
                }
            },
            (Some(_), None) => overlay.next(),
            (None, _) => staged.next(),
        }?;
        Some((row.0.as_slice(), row.1.as_deref()))
    })
}

impl EntityDatabase {
    /// Walk raw tree windows exactly as commit validation will. Pending
    /// cursors survive window boundaries. Consume them through the current
    /// tree key only, and drain the suffix only after proving tree exhaustion.
    fn walk_visible(
        &self,
        snapshot: EntitySnapshot,
        overlay: &EntityOverlayView,
        writes: &BTreeMap<Vec<u8>, Option<Vec<u8>>>,
        start: &EntityKey,
        end: &EntityKey,
        reverse: bool,
        limit: Option<usize>,
        mut record: impl FnMut(RangeWitness) -> io::Result<()>,
        mut visit: impl FnMut(&[u8], &[u8]) -> io::Result<ControlFlow<()>>,
    ) -> io::Result<()> {
        let tree = self.cow_tree();
        let mut pending = pending_rows(
            overlay,
            snapshot.sequence,
            writes,
            start.encoded(),
            end.encoded(),
            reverse,
        )
        .peekable();
        let mut cursor_start = start.0.clone();
        let mut cursor_end = end.0.clone();
        let mut window_limit = limit.unwrap_or(MAX_ENTITY_RANGE_ROWS);
        let mut dead_leaves = 0;
        let mut remaining = limit;
        let mut stream = (limit.is_none() && !tree.backend.is_cache_only()).then(|| StreamLeaves {
            blocks: self.block_store_shared(),
            parent: None,
            batch: Default::default(),
        });
        loop {
            let mut leaf_ids = Vec::new();
            let mut cut = None;
            let mut raw_count = 0;
            let mut stopped = false;
            if let Some(root) = snapshot.root {
                tree.visit_root(
                    root,
                    &cursor_start,
                    &cursor_end,
                    window_limit,
                    &mut ScanTrace {
                        leaves: limit.map(|_| &mut leaf_ids),
                        dead: &mut dead_leaves,
                        stream: stream.as_mut().map(|s| (self, s)),
                    },
                    0,
                    reverse,
                    &mut |key, _, value| {
                        raw_count += 1;
                        if raw_count == window_limit && remaining != Some(0) {
                            cut = Some(key.to_vec());
                        }
                        // A bounded transaction still witnesses the full raw
                        // window even when inserts filled the visible page.
                        if remaining == Some(0) {
                            return Ok(ControlFlow::Continue(()));
                        }
                        let mut visible = Some(value);
                        while let Some(&(k, v)) = pending.peek() {
                            let order = ordered_cmp(k, key, reverse);
                            if order.is_gt() {
                                break;
                            }
                            pending.next();
                            if order.is_eq() {
                                visible = v;
                                break;
                            }
                            if let Some(v) = v {
                                if visit(k, v)?.is_break() {
                                    stopped = true;
                                    return Ok(ControlFlow::Break(()));
                                }
                                if let Some(n) = &mut remaining {
                                    *n -= 1;
                                    if *n == 0 {
                                        return Ok(ControlFlow::Continue(()));
                                    }
                                }
                            }
                        }
                        if let Some(value) = visible {
                            validate_encoded_entity_key(key)?;
                            if visit(key, value)?.is_break() {
                                stopped = true;
                                return Ok(ControlFlow::Break(()));
                            }
                            if let Some(n) = &mut remaining {
                                *n -= 1;
                            }
                        }
                        Ok(ControlFlow::Continue(()))
                    },
                )?;
            }
            if limit.is_some() {
                record(RangeWitness {
                    start: cursor_start.clone(),
                    end: cursor_end.clone(),
                    leaf_ids,
                    reverse,
                    scan_limit: window_limit,
                })?;
            }
            if stopped || remaining == Some(0) {
                break;
            }
            if let Some(mut key) = cut {
                if reverse {
                    cursor_end = key;
                } else {
                    key.push(0);
                    cursor_start = key;
                }
                if cursor_start >= cursor_end {
                    break;
                }
                window_limit = MAX_ENTITY_RANGE_ROWS;
                continue;
            }
            for (key, value) in pending {
                if let Some(value) = value {
                    if visit(key, value)?.is_break() {
                        break;
                    }
                    if let Some(n) = &mut remaining {
                        *n -= 1;
                        if *n == 0 {
                            break;
                        }
                    }
                }
            }
            break;
        }
        if dead_leaves >= COMPACTION_HINT_THRESHOLD_LEAVES {
            self.record_compaction_hint(start.encoded(), end.encoded(), dead_leaves);
        }
        Ok(())
    }

    pub(super) fn scan_visible(
        &self,
        transaction: &mut EntityTransaction,
        start: &EntityKey,
        end: &EntityKey,
        limit: usize,
        reverse: bool,
    ) -> io::Result<Vec<(EntityKey, Vec<u8>)>> {
        self.require_usable_authority()?;
        self.ensure_transaction_instance(transaction)?;
        ensure_scan_scope(transaction, start, end)?;
        if start >= end || limit == 0 || limit > MAX_ENTITY_RANGE_ROWS {
            return Err(invalid_input("invalid or unbounded entity range"));
        }
        let previous_witness_count = transaction.range_witnesses.len();
        let mut reserved_bytes = 0_usize;
        let mut visible = Vec::with_capacity(limit);
        let result = self.walk_visible(
            transaction.snapshot,
            &transaction.overlay_view,
            &transaction.writes,
            start,
            end,
            reverse,
            Some(limit),
            |witness| {
                let bytes = range_witness_reservation_bytes(
                    &witness.start,
                    &witness.end,
                    witness.leaf_ids.capacity(),
                )?;
                let next_reserved = reserved_bytes
                    .checked_add(bytes)
                    .ok_or_else(|| invalid_data("range scan byte accounting overflow"))?;
                transaction.snapshot_pin.reserve_transaction_bytes(bytes)?;
                reserved_bytes = next_reserved;
                transaction
                    .range_witnesses
                    .try_reserve(1)
                    .map_err(crate::resource_exhaustion::reservation_error)?;
                transaction.range_witnesses.push(witness);
                Ok(())
            },
            |key, value| {
                visible.push((EntityKey::from_encoded(key.to_vec())?, value.to_vec()));
                Ok(ControlFlow::Continue(()))
            },
        );
        if result.is_err() {
            transaction.range_witnesses.truncate(previous_witness_count);
            if previous_witness_count == 0 {
                transaction.range_witnesses = Vec::new();
            }
            transaction
                .snapshot_pin
                .release_transaction_bytes(reserved_bytes);
        }
        result.map(|()| visible)
    }
}
