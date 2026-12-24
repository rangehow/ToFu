//! Reconstructible overlay indexes; no wire format or independent authority.
//!
//! Two copy-on-write B-Tree roots (minimum degree `B = 16`, 15..=31 records per
//! internal/leaf node) order shared records by `(key, version)` and
//! `(version, key)`. Capturing a view clones one root; updates copy only shared
//! search paths (3-4 nodes for tens of thousands of entries instead of ~14 in a
//! binary tree) and search contiguous cache-line slices via binary search.
//! Records and nodes charge their exact live allocation to the authority's
//! counter.

use std::cmp::Ordering;
use std::sync::{
    atomic::{AtomicUsize, Ordering::Relaxed},
    Arc,
};

const ARC_HEADER_BYTES: usize = 2 * std::mem::size_of::<usize>();
const B: usize = 16;
const MIN_RECORDS: usize = B - 1;
const MAX_RECORDS: usize = 2 * B - 1;

#[cfg(test)]
const MAX_NODE_BYTES: usize = std::mem::size_of::<Node>()
    + ARC_HEADER_BYTES
    + (MAX_RECORDS + 1) * std::mem::size_of::<Arc<Record>>()
    + (MAX_RECORDS + 2) * std::mem::size_of::<Arc<Node>>();

#[derive(Debug)]
pub(super) struct Record {
    pub key: Vec<u8>,
    pub value: Option<Vec<u8>>,
    pub sequence: u64,
    resident: Arc<AtomicUsize>,
    bytes: usize,
}

impl Record {
    pub(super) const FIXED_BYTES: usize = std::mem::size_of::<Self>() + ARC_HEADER_BYTES;

    pub fn new(
        key: Vec<u8>,
        value: Option<Vec<u8>>,
        sequence: u64,
        resident: &Arc<AtomicUsize>,
    ) -> Arc<Self> {
        let bytes = Self::FIXED_BYTES + key.capacity() + value.as_ref().map_or(0, Vec::capacity);
        resident.fetch_add(bytes, Relaxed);
        Arc::new(Self {
            key,
            value,
            sequence,
            resident: Arc::clone(resident),
            bytes,
        })
    }

    pub fn record_bytes(&self) -> usize {
        self.bytes
    }
}

impl Drop for Record {
    fn drop(&mut self) {
        self.resident.fetch_sub(self.bytes, Relaxed);
    }
}

type Link = Option<Arc<Node>>;

#[derive(Debug)]
struct Node {
    records: Vec<Arc<Record>>,
    children: Vec<Arc<Node>>,
    resident: Arc<AtomicUsize>,
    bytes: usize,
}

impl Node {
    fn measure(
        records: &[Arc<Record>],
        children: &[Arc<Node>],
        r_cap: usize,
        c_cap: usize,
    ) -> usize {
        let _ = (records, children);
        std::mem::size_of::<Self>()
            + ARC_HEADER_BYTES
            + r_cap * std::mem::size_of::<Arc<Record>>()
            + c_cap * std::mem::size_of::<Arc<Node>>()
    }

    fn measured_bytes(&self) -> usize {
        Self::measure(
            &self.records,
            &self.children,
            self.records.capacity(),
            self.children.capacity(),
        )
    }

    fn new_leaf(records: Vec<Arc<Record>>, resident: &Arc<AtomicUsize>) -> Arc<Self> {
        let bytes = Self::measure(&records, &[], records.capacity(), 0);
        resident.fetch_add(bytes, Relaxed);
        Arc::new(Self {
            records,
            children: Vec::new(),
            resident: Arc::clone(resident),
            bytes,
        })
    }

    fn new_internal(
        records: Vec<Arc<Record>>,
        children: Vec<Arc<Node>>,
        resident: &Arc<AtomicUsize>,
    ) -> Arc<Self> {
        let bytes = Self::measure(&records, &children, records.capacity(), children.capacity());
        resident.fetch_add(bytes, Relaxed);
        Arc::new(Self {
            records,
            children,
            resident: Arc::clone(resident),
            bytes,
        })
    }

    fn is_leaf(&self) -> bool {
        self.children.is_empty()
    }

    fn sync_bytes(&mut self) {
        let next = self.measured_bytes();
        if next > self.bytes {
            self.resident.fetch_add(next - self.bytes, Relaxed);
        } else if self.bytes > next {
            self.resident.fetch_sub(self.bytes - next, Relaxed);
        }
        self.bytes = next;
    }
}

impl Clone for Node {
    fn clone(&self) -> Self {
        let records = self.records.clone();
        let children = self.children.clone();
        let bytes = Self::measure(&records, &children, records.capacity(), children.capacity());
        self.resident.fetch_add(bytes, Relaxed);
        Self {
            records,
            children,
            resident: Arc::clone(&self.resident),
            bytes,
        }
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        self.resident.fetch_sub(self.bytes, Relaxed);
    }
}

fn compare<const BY_SEQUENCE: bool>(left: &Record, right: &Record) -> Ordering {
    if BY_SEQUENCE {
        left.sequence
            .cmp(&right.sequence)
            .then_with(|| left.key.cmp(&right.key))
    } else {
        left.key
            .cmp(&right.key)
            .then_with(|| left.sequence.cmp(&right.sequence))
    }
}

fn adjust_tree_bytes(tree_bytes: &mut usize, before: usize, after: usize) {
    if after >= before {
        *tree_bytes += after - before;
    } else {
        *tree_bytes -= before - after;
    }
}

fn make_mut_tracked<'a>(node_arc: &'a mut Arc<Node>, tree_bytes: &mut usize) -> &'a mut Node {
    let before = node_arc.bytes;
    let node = Arc::make_mut(node_arc);
    adjust_tree_bytes(tree_bytes, before, node.bytes);
    node
}

fn sync_tracked(node: &mut Node, tree_bytes: &mut usize) {
    let before = node.bytes;
    node.sync_bytes();
    adjust_tree_bytes(tree_bytes, before, node.bytes);
}

fn split_node(node: &mut Node, tree_bytes: &mut usize) -> (Arc<Record>, Arc<Node>) {
    let right_records = node.records.split_off(B);
    let median = node.records.pop().expect("full B-Tree node has median");
    let right = if node.is_leaf() {
        Node::new_leaf(right_records, &node.resident)
    } else {
        let right_children = node.children.split_off(B);
        Node::new_internal(right_records, right_children, &node.resident)
    };
    *tree_bytes += right.bytes;
    sync_tracked(node, tree_bytes);
    (median, right)
}

fn insert_rec<const S: bool>(
    node_arc: &mut Arc<Node>,
    record: Arc<Record>,
    tree_bytes: &mut usize,
) -> Result<Option<(Arc<Record>, Arc<Node>)>, &'static str> {
    let pos = match node_arc
        .records
        .binary_search_by(|existing| compare::<S>(existing, &record))
    {
        Ok(_) => return Err("duplicate overlay position"),
        Err(pos) => pos,
    };
    let node = make_mut_tracked(node_arc, tree_bytes);
    if node.is_leaf() {
        node.records.insert(pos, record);
        if node.records.len() > MAX_RECORDS {
            return Ok(Some(split_node(node, tree_bytes)));
        }
        sync_tracked(node, tree_bytes);
        return Ok(None);
    }
    if let Some((promoted, right_child)) =
        insert_rec::<S>(&mut node.children[pos], record, tree_bytes)?
    {
        node.records.insert(pos, promoted);
        node.children.insert(pos + 1, right_child);
        if node.records.len() > MAX_RECORDS {
            return Ok(Some(split_node(node, tree_bytes)));
        }
        sync_tracked(node, tree_bytes);
    }
    Ok(None)
}

fn fix_child_underflow(parent: &mut Node, idx: usize, tree_bytes: &mut usize) {
    if parent.children[idx].records.len() >= MIN_RECORDS {
        return;
    }
    if idx > 0 && parent.children[idx - 1].records.len() > MIN_RECORDS {
        let (left_record, left_child) = {
            let left = make_mut_tracked(&mut parent.children[idx - 1], tree_bytes);
            let record = left.records.pop().expect("left sibling non-empty");
            let child = (!left.is_leaf()).then(|| left.children.pop().expect("left child"));
            sync_tracked(left, tree_bytes);
            (record, child)
        };
        let separator = std::mem::replace(&mut parent.records[idx - 1], left_record);
        let target = make_mut_tracked(&mut parent.children[idx], tree_bytes);
        target.records.insert(0, separator);
        if let Some(child) = left_child {
            target.children.insert(0, child);
        }
        sync_tracked(target, tree_bytes);
        return;
    }
    if idx + 1 < parent.children.len() && parent.children[idx + 1].records.len() > MIN_RECORDS {
        let (right_record, right_child) = {
            let right = make_mut_tracked(&mut parent.children[idx + 1], tree_bytes);
            let record = right.records.remove(0);
            let child = (!right.is_leaf()).then(|| right.children.remove(0));
            sync_tracked(right, tree_bytes);
            (record, child)
        };
        let separator = std::mem::replace(&mut parent.records[idx], right_record);
        let target = make_mut_tracked(&mut parent.children[idx], tree_bytes);
        target.records.push(separator);
        if let Some(child) = right_child {
            target.children.push(child);
        }
        sync_tracked(target, tree_bytes);
        return;
    }
    let left_idx = if idx > 0 { idx - 1 } else { idx };
    let separator = parent.records.remove(left_idx);
    let right_arc = parent.children.remove(left_idx + 1);
    *tree_bytes -= right_arc.bytes;
    let left = make_mut_tracked(&mut parent.children[left_idx], tree_bytes);
    left.records.push(separator);
    match Arc::try_unwrap(right_arc) {
        Ok(mut right) => {
            left.records.append(&mut right.records);
            left.children.append(&mut right.children);
            right.sync_bytes();
        }
        Err(right) => {
            left.records.extend(right.records.iter().cloned());
            left.children.extend(right.children.iter().cloned());
        }
    }
    sync_tracked(left, tree_bytes);
    sync_tracked(parent, tree_bytes);
}

fn remove_min(node_arc: &mut Arc<Node>, tree_bytes: &mut usize) -> Arc<Record> {
    let node = make_mut_tracked(node_arc, tree_bytes);
    if node.is_leaf() {
        let min = node.records.remove(0);
        sync_tracked(node, tree_bytes);
        return min;
    }
    let min = remove_min(&mut node.children[0], tree_bytes);
    fix_child_underflow(node, 0, tree_bytes);
    min
}

fn remove_rec<const S: bool>(
    node_arc: &mut Arc<Node>,
    record: &Record,
    tree_bytes: &mut usize,
) -> Result<(), &'static str> {
    let found = node_arc
        .records
        .binary_search_by(|existing| compare::<S>(existing, record));
    if node_arc.is_leaf() && found.is_err() {
        return Err("missing overlay position");
    }
    let node = make_mut_tracked(node_arc, tree_bytes);
    match found {
        Ok(idx) => {
            if node.is_leaf() {
                node.records.remove(idx);
                sync_tracked(node, tree_bytes);
            } else {
                let successor = remove_min(&mut node.children[idx + 1], tree_bytes);
                node.records[idx] = successor;
                fix_child_underflow(node, idx + 1, tree_bytes);
            }
        }
        Err(idx) => {
            remove_rec::<S>(&mut node.children[idx], record, tree_bytes)?;
            fix_child_underflow(node, idx, tree_bytes);
        }
    }
    Ok(())
}

#[derive(Clone, Debug, Default)]
pub(super) struct Index<const BY_SEQUENCE: bool> {
    root: Link,
    node_bytes: usize,
}

impl<const BY_SEQUENCE: bool> Index<BY_SEQUENCE> {
    pub fn node_bytes(&self) -> usize {
        self.node_bytes
    }

    pub fn try_insert(&mut self, record: Arc<Record>) -> Result<(), &'static str> {
        let Some(root) = self.root.as_mut() else {
            let resident = Arc::clone(&record.resident);
            let mut records = Vec::with_capacity(4);
            records.push(record);
            let leaf = Node::new_leaf(records, &resident);
            self.node_bytes += leaf.bytes;
            self.root = Some(leaf);
            return Ok(());
        };
        if let Some((median, right)) =
            insert_rec::<BY_SEQUENCE>(root, record, &mut self.node_bytes)?
        {
            let resident = Arc::clone(&median.resident);
            let left = self.root.take().expect("root exists");
            let new_root = Node::new_internal(vec![median], vec![left, right], &resident);
            self.node_bytes += new_root.bytes;
            self.root = Some(new_root);
        }
        Ok(())
    }

    pub fn insert(&mut self, record: Arc<Record>) {
        let _ = self.try_insert(record);
    }

    pub fn try_remove(&mut self, record: &Record) -> Result<(), &'static str> {
        let Some(root) = self.root.as_mut() else {
            return Err("missing overlay position");
        };
        remove_rec::<BY_SEQUENCE>(root, record, &mut self.node_bytes)?;
        if root.records.is_empty() {
            let old_root_bytes = root.bytes;
            if root.children.is_empty() {
                self.root = None;
            } else {
                let promoted = Arc::clone(&root.children[0]);
                self.root = Some(promoted);
            }
            self.node_bytes -= old_root_bytes;
        }
        Ok(())
    }

    pub fn remove(&mut self, record: &Record) {
        let _ = self.try_remove(record);
    }

    /// Last record satisfying a monotonic prefix predicate, in logarithmic work.
    pub fn floor(&self, mut at_or_before: impl FnMut(&Record) -> bool) -> Option<&Arc<Record>> {
        let mut current = self.root.as_deref();
        let mut found = None;
        while let Some(node) = current {
            let pos = node.records.partition_point(|record| at_or_before(record));
            if pos > 0 {
                found = Some(&node.records[pos - 1]);
            }
            current = if node.is_leaf() {
                None
            } else {
                Some(&node.children[pos])
            };
        }
        found
    }

    /// Seek to a suffix (forward) or prefix (reverse), borrowing all payloads.
    pub fn cursor(&self, reverse: bool, mut included: impl FnMut(&Record) -> bool) -> Cursor<'_> {
        let mut stack = Vec::with_capacity(8);
        let mut current = self.root.as_deref();
        while let Some(node) = current {
            if reverse {
                let pos = node.records.partition_point(|record| included(record));
                if pos > 0 {
                    stack.push((node, pos - 1));
                }
                current = if node.is_leaf() {
                    None
                } else {
                    Some(&node.children[pos])
                };
            } else {
                let pos = node.records.partition_point(|record| !included(record));
                if pos < node.records.len() {
                    stack.push((node, pos));
                }
                current = if node.is_leaf() {
                    None
                } else {
                    Some(&node.children[pos])
                };
            }
        }
        Cursor { stack, reverse }
    }
}

pub(super) struct Cursor<'a> {
    stack: Vec<(&'a Node, usize)>,
    reverse: bool,
}

impl<'a> Iterator for Cursor<'a> {
    type Item = &'a Arc<Record>;
    fn next(&mut self) -> Option<Self::Item> {
        let (node, idx) = self.stack.pop()?;
        let item = &node.records[idx];
        if self.reverse {
            if idx > 0 {
                self.stack.push((node, idx - 1));
            }
            if !node.is_leaf() {
                let mut child = &*node.children[idx];
                loop {
                    self.stack.push((child, child.records.len() - 1));
                    if child.is_leaf() {
                        break;
                    }
                    child = child.children.last().expect("internal node has children");
                }
            }
        } else {
            if idx + 1 < node.records.len() {
                self.stack.push((node, idx + 1));
            }
            if !node.is_leaf() {
                let mut child = &*node.children[idx + 1];
                loop {
                    self.stack.push((child, 0));
                    if child.is_leaf() {
                        break;
                    }
                    child = &child.children[0];
                }
            }
        }
        Some(item)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicate_insert_and_missing_remove_return_typed_errors_without_panicking() {
        let resident = Arc::new(AtomicUsize::new(0));
        let mut index = Index::<false>::default();
        let record = Record::new(b"k".to_vec(), Some(b"v".to_vec()), 7, &resident);
        index.try_insert(Arc::clone(&record)).unwrap();
        assert_eq!(
            index.try_insert(Arc::clone(&record)),
            Err("duplicate overlay position")
        );
        let missing = Record::new(b"missing".to_vec(), None, 8, &resident);
        assert_eq!(index.try_remove(&missing), Err("missing overlay position"));
        let mut empty = Index::<false>::default();
        assert_eq!(empty.try_remove(&missing), Err("missing overlay position"));
        // Legacy wrappers stay panic-free on inconsistent overlay state.
        empty.remove(&missing);
        index.remove(&missing);
    }

    #[test]
    fn point_lookup_and_snapshot_capture_do_not_walk_the_backlog() {
        let resident = Arc::new(AtomicUsize::new(0));
        let mut index = Index::<false>::default();
        for sequence in 0..12_000u64 {
            index.insert(Record::new(
                sequence.to_be_bytes().to_vec(),
                None,
                sequence,
                &resident,
            ));
        }
        let before = resident.load(Relaxed);
        let pinned = index.clone();
        assert_eq!(resident.load(Relaxed), before);
        assert!(Arc::ptr_eq(
            index.root.as_ref().unwrap(),
            pinned.root.as_ref().unwrap()
        ));
        for key in [0u64, 500, 6_000, 11_999, 12_001] {
            let mut probes = 0;
            let found = pinned.floor(|record| {
                probes += 1;
                record.key.as_slice() <= key.to_be_bytes().as_slice()
            });
            assert_eq!(found.unwrap().sequence, key.min(11_999));
            assert!(
                probes <= 2 * 14,
                "lookup visited {probes} of 12,000 positions"
            );
        }
        index.insert(Record::new(
            12_000u64.to_be_bytes().to_vec(),
            None,
            12_000,
            &resident,
        ));
        let payload_charge = std::mem::size_of::<Record>() + ARC_HEADER_BYTES + 8;
        assert!(resident.load(Relaxed) - before <= payload_charge + 6 * MAX_NODE_BYTES);
        assert_eq!(pinned.floor(|_| true).unwrap().sequence, 11_999);
        drop(index);
        drop(pinned);
        assert_eq!(resident.load(Relaxed), 0);
    }

    fn check(
        node: &Node,
        is_root: bool,
        lower: Option<&Record>,
        upper: Option<&Record>,
    ) -> (usize, usize) {
        assert!(!node.records.is_empty());
        assert!(node.records.len() <= MAX_RECORDS);
        if !is_root {
            assert!(node.records.len() >= MIN_RECORDS);
        }
        assert_eq!(node.bytes, node.measured_bytes());
        for pair in node.records.windows(2) {
            assert_eq!(compare::<false>(&pair[0], &pair[1]), Ordering::Less);
        }
        if let Some(lower) = lower {
            assert_eq!(compare::<false>(lower, &node.records[0]), Ordering::Less);
        }
        if let Some(upper) = upper {
            assert_eq!(
                compare::<false>(node.records.last().unwrap(), upper),
                Ordering::Less
            );
        }
        if node.is_leaf() {
            return (node.records.len(), 1);
        }
        assert_eq!(node.children.len(), node.records.len() + 1);
        let mut total = node.records.len();
        let mut expected_depth = None;
        for (i, child) in node.children.iter().enumerate() {
            let child_lower = if i == 0 {
                lower
            } else {
                Some(&*node.records[i - 1])
            };
            let child_upper = if i == node.records.len() {
                upper
            } else {
                Some(&*node.records[i])
            };
            let (count, depth) = check(child, false, child_lower, child_upper);
            if let Some(prev_depth) = expected_depth {
                assert_eq!(depth, prev_depth, "all B-Tree leaves must have equal depth");
            } else {
                expected_depth = Some(depth);
            }
            total += count;
        }
        (total, expected_depth.unwrap() + 1)
    }

    fn check_root(index: &Index<false>) -> usize {
        fn sum_bytes(node: &Node) -> usize {
            node.bytes
                + node
                    .children
                    .iter()
                    .map(|child| sum_bytes(child))
                    .sum::<usize>()
        }
        match &index.root {
            None => {
                assert_eq!(index.node_bytes(), 0);
                0
            }
            Some(node) => {
                assert_eq!(index.node_bytes(), sum_bytes(node));
                check(node, true, None, None).0
            }
        }
    }

    #[test]
    fn indexed_paths_balance_sorted_and_permuted_mutations_without_changing_pins() {
        let resident = Arc::new(AtomicUsize::new(0));
        for sorted in [true, false] {
            let mut index = Index::<false>::default();
            let mut records = Vec::new();
            for n in 0..2048u64 {
                let key = if sorted { n } else { (n * 1597) % 2048 };
                let record =
                    Record::new(key.to_be_bytes().to_vec(), Some(vec![1; 17]), n, &resident);
                index.insert(Arc::clone(&record));
                records.push(record);
                assert_eq!(check_root(&index), records.len());
            }
            let pinned = index.clone();
            assert!(Arc::ptr_eq(
                index.root.as_ref().unwrap(),
                pinned.root.as_ref().unwrap()
            ));
            for (n, record) in records.iter().enumerate() {
                index.remove(record);
                assert_eq!(check_root(&index), records.len() - n - 1);
            }
            assert_eq!(check_root(&pinned), 2048);
            drop(pinned);
            drop(records);
            drop(index);
            assert_eq!(resident.load(Relaxed), 0);
        }
    }

    #[test]
    fn cursor_forward_and_reverse_match_exact_ordered_slices() {
        let resident = Arc::new(AtomicUsize::new(0));
        let mut index = Index::<false>::default();
        for n in 0..1_500u64 {
            let key = (n * 7919) % 1_500;
            index.insert(Record::new(
                key.to_be_bytes().to_vec(),
                None,
                key,
                &resident,
            ));
        }
        for boundary in [0u64, 1, 15, 16, 31, 32, 255, 749, 1499, 1500] {
            let bound = boundary.to_be_bytes();
            let forward: Vec<u64> = index
                .cursor(false, |r| r.key.as_slice() >= bound.as_slice())
                .map(|r| r.sequence)
                .collect();
            let expected_fwd: Vec<u64> = (boundary..1_500).collect();
            assert_eq!(forward, expected_fwd, "forward boundary {boundary}");

            let reverse: Vec<u64> = index
                .cursor(true, |r| r.key.as_slice() < bound.as_slice())
                .map(|r| r.sequence)
                .collect();
            let expected_rev: Vec<u64> = (0..boundary).rev().collect();
            assert_eq!(reverse, expected_rev, "reverse boundary {boundary}");
        }
        drop(index);
        assert_eq!(resident.load(Relaxed), 0);
    }
}
