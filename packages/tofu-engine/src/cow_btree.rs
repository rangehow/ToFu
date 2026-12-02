//! Persistent content-addressed Copy-on-Write (COW) B+Tree with structural
//! O(1)-subtree-skipping diff and 3-way structural merge.
//!
//! ## Responsibility
//! Maps arbitrary sorted `Vec<u8>` keys to `Vec<u8>` values over immutable
//! content-addressed pages stored in [`BlockStore`].
//!
//! ## Structure & Invariants
//! - Branching factor `B = 32`:
//!   - Non-root leaves hold `16..=32` sorted `(key, value)` pairs.
//!   - Root leaf holds `1..=32` pairs (empty tree is represented by `root = None`).
//!   - Non-root internal nodes hold `16..=32` child `BlockId`s (`15..=31` separator keys).
//!   - Root internal node holds `2..=32` children (a 1-child root collapses immediately).
//! - Keys inside every page are front-coded (prefix-compressed) with LEB128 varints.
//! - **Batched COW rebuild** (`apply_batch`): touches ONLY modified root-to-leaf
//!   paths, performs **tombstone-free true COW deletion** with sibling
//!   redistribution/merging, and flushes all new pages in a single batched write.
//! - **Structural COW diff** (`diff_trees`): skips any subtree where
//!   `left_child_id == right_child_id` in O(1) without reading its blocks — even
//!   across splits, merges, and differing tree heights.
//! - **3-way structural merge** (`merge_trees`): computes `diff(base, src)` and
//!   `diff(base, dst)` structurally, detects exact key-level conflicts, and
//!   applies merged changes to `dst` under [`ConflictPolicy`].

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::block::{BlockId, BlockStore};
use crate::error::{EngineError, Result};

/// Branching factor `B` of the COW B+Tree.
pub const BTREE_ORDER: usize = 32;
/// Minimum entries in a non-root leaf page.
pub const MIN_LEAF_ENTRIES: usize = BTREE_ORDER / 2; // 16
/// Maximum entries in a leaf page.
pub const MAX_LEAF_ENTRIES: usize = BTREE_ORDER; // 32
/// Minimum children in a non-root internal page.
pub const MIN_INTERNAL_CHILDREN: usize = BTREE_ORDER / 2; // 16
/// Maximum children in an internal page.
pub const MAX_INTERNAL_CHILDREN: usize = BTREE_ORDER; // 32

const PAGE_MAGIC: &[u8; 4] = b"TBPT";
const PAGE_VERSION: u8 = 1;
const PAGE_KIND_LEAF: u8 = 1;
const PAGE_KIND_INTERNAL: u8 = 2;

/// One key-level difference produced by [`diff_trees`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum TreeDiff {
    Added {
        key: Vec<u8>,
        value: Vec<u8>,
    },
    Removed {
        key: Vec<u8>,
        old_value: Vec<u8>,
    },
    Modified {
        key: Vec<u8>,
        old_value: Vec<u8>,
        new_value: Vec<u8>,
    },
}

impl TreeDiff {
    /// Returns the key affected by this diff entry.
    pub fn key(&self) -> &[u8] {
        match self {
            TreeDiff::Added { key, .. }
            | TreeDiff::Removed { key, .. }
            | TreeDiff::Modified { key, .. } => key,
        }
    }
}

/// Telemetry counters produced by [`diff_trees`], proving O(1) subtree skips.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct DiffStats {
    pub subtrees_skipped: u64,
    pub blocks_read: u64,
    pub added: u64,
    pub removed: u64,
    pub modified: u64,
}

/// Conflict resolution strategy for 3-way structural merges ([`merge_trees`]).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum ConflictPolicy {
    /// Abort without modifying destination if any conflicting key is found.
    #[default]
    AbortOnConflict,
    /// Prefer the source branch's value/deletion on conflict.
    SourceWins,
    /// Keep the destination branch's value/deletion on conflict.
    DestinationWins,
}

/// Exact key-level conflict recorded during a 3-way merge.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MergeConflict {
    pub key: Vec<u8>,
    pub base_value: Option<Vec<u8>>,
    pub src_value: Option<Vec<u8>>,
    pub dst_value: Option<Vec<u8>>,
}

/// Outcome of [`merge_trees`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TreeMergeResult {
    pub merged_root: Option<BlockId>,
    pub applied_from_src: u64,
    pub conflicts: Vec<MergeConflict>,
    pub aborted: bool,
    pub src_diff_stats: DiffStats,
    pub dst_diff_stats: DiffStats,
}

/// Statistics returned by [`verify_tree`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct TreeVerifyStats {
    pub blocks_verified: u64,
    pub leaf_pages: u64,
    pub internal_pages: u64,
    pub total_keys: u64,
    pub height: u8,
}

/// Extracts child `BlockId`s from a decoded B+Tree page (`Vec::new()` for leaf pages).
pub(crate) fn extract_child_block_ids(raw: &[u8]) -> Result<Vec<BlockId>> {
    match BTreeNode::decode(raw)? {
        BTreeNode::Leaf(_) => Ok(Vec::new()),
        BTreeNode::Internal(internal) => Ok(internal.children),
    }
}

// ============================================================================
// Internal Page Representation & Front-Coded Binary Codec
// ============================================================================

#[derive(Clone, Debug)]
struct LeafNode {
    entries: Vec<(Vec<u8>, Vec<u8>)>,
}

#[derive(Clone, Debug)]
struct InternalNode {
    /// Height above leaves (`1` = children are leaves, `2` = children are height-1 internals).
    height: u8,
    /// Strictly sorted separator keys (`keys.len() + 1 == children.len()`).
    keys: Vec<Vec<u8>>,
    /// Content-addressed child `BlockId`s.
    children: Vec<BlockId>,
}

#[derive(Clone, Debug)]
enum BTreeNode {
    Leaf(LeafNode),
    Internal(InternalNode),
}

impl BTreeNode {
    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(PAGE_MAGIC);
        out.push(PAGE_VERSION);
        match self {
            BTreeNode::Leaf(leaf) => {
                out.push(PAGE_KIND_LEAF);
                out.extend_from_slice(&(leaf.entries.len() as u16).to_le_bytes());
                let keys: Vec<&[u8]> = leaf.entries.iter().map(|(k, _)| k.as_slice()).collect();
                encode_front_coded_keys(&keys, &mut out);
                for (_, v) in &leaf.entries {
                    write_varint(v.len() as u64, &mut out);
                    out.extend_from_slice(v);
                }
            }
            BTreeNode::Internal(internal) => {
                out.push(PAGE_KIND_INTERNAL);
                out.extend_from_slice(&(internal.keys.len() as u16).to_le_bytes());
                out.push(internal.height);
                let keys: Vec<&[u8]> = internal.keys.iter().map(Vec::as_slice).collect();
                encode_front_coded_keys(&keys, &mut out);
                for child in &internal.children {
                    out.extend_from_slice(child.as_bytes());
                }
            }
        }
        out
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < 8 {
            return Err(EngineError::Corruption("B+Tree page truncated".into()));
        }
        if &bytes[0..4] != PAGE_MAGIC {
            return Err(EngineError::Corruption("invalid B+Tree page magic".into()));
        }
        if bytes[4] != PAGE_VERSION {
            return Err(EngineError::Corruption(format!(
                "unsupported B+Tree page version {}",
                bytes[4]
            )));
        }
        let kind = bytes[5];
        let count = u16::from_le_bytes(bytes[6..8].try_into().unwrap()) as usize;
        let mut cursor = 8usize;

        match kind {
            PAGE_KIND_LEAF => {
                let keys = decode_front_coded_keys(bytes, &mut cursor, count)?;
                let mut entries = Vec::with_capacity(count);
                for key in keys {
                    let vlen = read_varint(bytes, &mut cursor)? as usize;
                    let end = cursor.checked_add(vlen).ok_or_else(|| {
                        EngineError::Corruption("leaf value length overflow".into())
                    })?;
                    if end > bytes.len() {
                        return Err(EngineError::Corruption("leaf value truncated".into()));
                    }
                    let val = bytes[cursor..end].to_vec();
                    cursor = end;
                    entries.push((key, val));
                }
                if cursor != bytes.len() {
                    return Err(EngineError::Corruption(
                        "trailing bytes in B+Tree leaf page".into(),
                    ));
                }
                Ok(BTreeNode::Leaf(LeafNode { entries }))
            }
            PAGE_KIND_INTERNAL => {
                if cursor >= bytes.len() {
                    return Err(EngineError::Corruption(
                        "internal page missing height byte".into(),
                    ));
                }
                let height = bytes[cursor];
                cursor += 1;
                if height == 0 {
                    return Err(EngineError::Corruption(
                        "internal page height must be >= 1".into(),
                    ));
                }
                let keys = decode_front_coded_keys(bytes, &mut cursor, count)?;
                let child_count = count + 1;
                let children_bytes = child_count
                    .checked_mul(32)
                    .ok_or_else(|| EngineError::Corruption("child count overflow".into()))?;
                let end = cursor
                    .checked_add(children_bytes)
                    .ok_or_else(|| EngineError::Corruption("child section overflow".into()))?;
                if end != bytes.len() {
                    return Err(EngineError::Corruption(format!(
                        "internal page child bytes mismatch: expected {end}, got {}",
                        bytes.len()
                    )));
                }
                let mut children = Vec::with_capacity(child_count);
                for i in 0..child_count {
                    let start = cursor + i * 32;
                    let mut raw = [0u8; 32];
                    raw.copy_from_slice(&bytes[start..start + 32]);
                    children.push(BlockId::from_bytes(raw));
                }
                Ok(BTreeNode::Internal(InternalNode {
                    height,
                    keys,
                    children,
                }))
            }
            other => Err(EngineError::Corruption(format!(
                "unknown B+Tree page kind {other}"
            ))),
        }
    }
}

fn encode_front_coded_keys(keys: &[&[u8]], out: &mut Vec<u8>) {
    let mut prev: &[u8] = &[];
    for key in keys {
        let shared = longest_common_prefix(prev, key);
        let suffix = &key[shared..];
        write_varint(shared as u64, out);
        write_varint(suffix.len() as u64, out);
        out.extend_from_slice(suffix);
        prev = key;
    }
}

fn decode_front_coded_keys(bytes: &[u8], cursor: &mut usize, count: usize) -> Result<Vec<Vec<u8>>> {
    let mut keys: Vec<Vec<u8>> = Vec::with_capacity(count);
    for _ in 0..count {
        let shared = read_varint(bytes, cursor)? as usize;
        let suffix_len = read_varint(bytes, cursor)? as usize;
        let prev = keys.last().map(Vec::as_slice).unwrap_or(&[]);
        if shared > prev.len() {
            return Err(EngineError::Corruption(format!(
                "front-coded shared prefix {shared} exceeds previous key len {}",
                prev.len()
            )));
        }
        let end = cursor
            .checked_add(suffix_len)
            .ok_or_else(|| EngineError::Corruption("key suffix length overflow".into()))?;
        if end > bytes.len() {
            return Err(EngineError::Corruption("front-coded key truncated".into()));
        }
        let mut key = Vec::with_capacity(shared + suffix_len);
        key.extend_from_slice(&prev[..shared]);
        key.extend_from_slice(&bytes[*cursor..end]);
        *cursor = end;
        keys.push(key);
    }
    Ok(keys)
}

fn longest_common_prefix(a: &[u8], b: &[u8]) -> usize {
    a.iter().zip(b.iter()).take_while(|(x, y)| x == y).count()
}

fn write_varint(mut n: u64, out: &mut Vec<u8>) {
    loop {
        let mut byte = (n & 0x7F) as u8;
        n >>= 7;
        if n != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if n == 0 {
            break;
        }
    }
}

fn read_varint(bytes: &[u8], cursor: &mut usize) -> Result<u64> {
    let mut value = 0u64;
    let mut shift = 0u32;
    loop {
        if *cursor >= bytes.len() {
            return Err(EngineError::Corruption("truncated varint".into()));
        }
        let byte = bytes[*cursor];
        *cursor += 1;
        value |= ((byte & 0x7F) as u64)
            .checked_shl(shift)
            .ok_or_else(|| EngineError::Corruption("varint overflow".into()))?;
        if (byte & 0x80) == 0 {
            return Ok(value);
        }
        shift += 7;
        if shift >= 64 {
            return Err(EngineError::Corruption("varint exceeds 64 bits".into()));
        }
    }
}

fn load_node(store: &BlockStore, id: &BlockId) -> Result<BTreeNode> {
    let bytes = store.get_block_shared(id)?;
    BTreeNode::decode(&bytes)
}

fn child_index_for_key(keys: &[Vec<u8>], key: &[u8]) -> usize {
    // Find first separator > key -> that index IS the child index!
    // (All keys in child[i] are < keys[i], and >= keys[i - 1].)
    keys.partition_point(|sep| sep.as_slice() <= key)
}

enum PageLookup {
    Found(Vec<u8>),
    NotFound,
    Descend(BlockId),
}

/// Performs a direct point lookup against an encoded front-coded page without
/// allocating `Vec<Vec<u8>>` for all keys or copying non-matching values.
fn lookup_in_encoded_page(
    bytes: &[u8],
    target: &[u8],
    key_buf: &mut Vec<u8>,
) -> Result<PageLookup> {
    if bytes.len() < 8 {
        return Err(EngineError::Corruption("B+Tree page truncated".into()));
    }
    if &bytes[0..4] != PAGE_MAGIC {
        return Err(EngineError::Corruption("invalid B+Tree page magic".into()));
    }
    if bytes[4] != PAGE_VERSION {
        return Err(EngineError::Corruption(format!(
            "unsupported B+Tree page version {}",
            bytes[4]
        )));
    }
    let kind = bytes[5];
    let count = u16::from_le_bytes(bytes[6..8].try_into().unwrap()) as usize;
    let mut cursor = 8usize;

    match kind {
        PAGE_KIND_LEAF => {
            key_buf.clear();
            let mut match_idx: Option<usize> = None;
            for idx in 0..count {
                let shared = read_varint(bytes, &mut cursor)? as usize;
                let suffix_len = read_varint(bytes, &mut cursor)? as usize;
                if shared > key_buf.len() {
                    return Err(EngineError::Corruption(format!(
                        "front-coded shared prefix {shared} exceeds previous key len {}",
                        key_buf.len()
                    )));
                }
                let end = cursor
                    .checked_add(suffix_len)
                    .ok_or_else(|| EngineError::Corruption("key suffix length overflow".into()))?;
                if end > bytes.len() {
                    return Err(EngineError::Corruption("front-coded key truncated".into()));
                }
                key_buf.truncate(shared);
                key_buf.extend_from_slice(&bytes[cursor..end]);
                cursor = end;
                if match_idx.is_none() && key_buf.as_slice() == target {
                    match_idx = Some(idx);
                }
            }

            let mut matched_val: Option<Vec<u8>> = None;
            for idx in 0..count {
                let vlen = read_varint(bytes, &mut cursor)? as usize;
                let end = cursor
                    .checked_add(vlen)
                    .ok_or_else(|| EngineError::Corruption("leaf value length overflow".into()))?;
                if end > bytes.len() {
                    return Err(EngineError::Corruption("leaf value truncated".into()));
                }
                if match_idx == Some(idx) {
                    matched_val = Some(bytes[cursor..end].to_vec());
                }
                cursor = end;
            }
            if cursor != bytes.len() {
                return Err(EngineError::Corruption(
                    "trailing bytes in B+Tree leaf page".into(),
                ));
            }
            Ok(match matched_val {
                Some(v) => PageLookup::Found(v),
                None => PageLookup::NotFound,
            })
        }
        PAGE_KIND_INTERNAL => {
            if cursor >= bytes.len() {
                return Err(EngineError::Corruption(
                    "internal page missing height byte".into(),
                ));
            }
            let height = bytes[cursor];
            cursor += 1;
            if height == 0 {
                return Err(EngineError::Corruption(
                    "internal page height must be >= 1".into(),
                ));
            }

            key_buf.clear();
            let mut child_idx = 0usize;
            for _ in 0..count {
                let shared = read_varint(bytes, &mut cursor)? as usize;
                let suffix_len = read_varint(bytes, &mut cursor)? as usize;
                if shared > key_buf.len() {
                    return Err(EngineError::Corruption(format!(
                        "front-coded shared prefix {shared} exceeds previous key len {}",
                        key_buf.len()
                    )));
                }
                let end = cursor
                    .checked_add(suffix_len)
                    .ok_or_else(|| EngineError::Corruption("key suffix length overflow".into()))?;
                if end > bytes.len() {
                    return Err(EngineError::Corruption("front-coded key truncated".into()));
                }
                key_buf.truncate(shared);
                key_buf.extend_from_slice(&bytes[cursor..end]);
                cursor = end;
                if key_buf.as_slice() <= target {
                    child_idx += 1;
                }
            }

            let child_count = count + 1;
            let children_bytes = child_count
                .checked_mul(32)
                .ok_or_else(|| EngineError::Corruption("child count overflow".into()))?;
            let end = cursor
                .checked_add(children_bytes)
                .ok_or_else(|| EngineError::Corruption("child section overflow".into()))?;
            if end != bytes.len() {
                return Err(EngineError::Corruption(format!(
                    "internal page child bytes mismatch: expected {end}, got {}",
                    bytes.len()
                )));
            }
            let start = cursor + child_idx * 32;
            let mut raw = [0u8; 32];
            raw.copy_from_slice(&bytes[start..start + 32]);
            Ok(PageLookup::Descend(BlockId::from_bytes(raw)))
        }
        other => Err(EngineError::Corruption(format!(
            "unknown B+Tree page kind {other}"
        ))),
    }
}

// ============================================================================
// Point Lookup, Prefix Scan, Range Scan
// ============================================================================

/// Point lookup of `key` in the immutable tree rooted at `root`.
pub fn get(store: &BlockStore, root: Option<BlockId>, key: &[u8]) -> Result<Option<Vec<u8>>> {
    let Some(mut current_id) = root else {
        return Ok(None);
    };
    let mut key_buf = Vec::with_capacity(64);
    loop {
        let page_bytes = store.get_block_shared(&current_id)?;
        match lookup_in_encoded_page(&page_bytes, key, &mut key_buf)? {
            PageLookup::Found(val) => return Ok(Some(val)),
            PageLookup::NotFound => return Ok(None),
            PageLookup::Descend(next_id) => current_id = next_id,
        }
    }
}

/// Scans all `(key, value)` pairs whose keys begin with `prefix`, in sorted order.
pub fn scan_prefix(
    store: &BlockStore,
    root: Option<BlockId>,
    prefix: &[u8],
) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
    let end = next_prefix_bound(prefix);
    scan_range(
        store,
        root,
        if prefix.is_empty() {
            None
        } else {
            Some(prefix)
        },
        end.as_deref(),
        None,
    )
}

/// Scans `(key, value)` pairs in the half-open range `[start, end)` up to `limit`.
pub fn scan_range(
    store: &BlockStore,
    root: Option<BlockId>,
    start: Option<&[u8]>,
    end: Option<&[u8]>,
    limit: Option<usize>,
) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
    if limit == Some(0) {
        return Ok(Vec::new());
    }
    if let (Some(s), Some(e)) = (start, end) {
        if s >= e {
            return Ok(Vec::new());
        }
    }
    let Some(root_id) = root else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    scan_range_rec(store, root_id, start, end, limit, &mut out)?;
    Ok(out)
}

fn scan_range_rec(
    store: &BlockStore,
    node_id: BlockId,
    start: Option<&[u8]>,
    end: Option<&[u8]>,
    limit: Option<usize>,
    out: &mut Vec<(Vec<u8>, Vec<u8>)>,
) -> Result<bool> {
    if let Some(lim) = limit {
        if out.len() >= lim {
            return Ok(true);
        }
    }
    match load_node(store, &node_id)? {
        BTreeNode::Leaf(leaf) => {
            let start_idx = match start {
                Some(s) => leaf.entries.partition_point(|(k, _)| k.as_slice() < s),
                None => 0,
            };
            for (k, v) in &leaf.entries[start_idx..] {
                if let Some(e) = end {
                    if k.as_slice() >= e {
                        return Ok(true);
                    }
                }
                out.push((k.clone(), v.clone()));
                if let Some(lim) = limit {
                    if out.len() >= lim {
                        return Ok(true);
                    }
                }
            }
            Ok(false)
        }
        BTreeNode::Internal(internal) => {
            let first_child = match start {
                Some(s) => child_index_for_key(&internal.keys, s),
                None => 0,
            };
            for i in first_child..internal.children.len() {
                if let Some(e) = end {
                    if i > 0 && internal.keys[i - 1].as_slice() >= e {
                        return Ok(true);
                    }
                }
                if scan_range_rec(store, internal.children[i], start, end, limit, out)? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
    }
}

/// Computes the exclusive upper bound for a prefix scan (`None` if all bytes are `0xFF`).
fn next_prefix_bound(prefix: &[u8]) -> Option<Vec<u8>> {
    let mut bound = prefix.to_vec();
    while let Some(last) = bound.pop() {
        if last < u8::MAX {
            bound.push(last + 1);
            return Some(bound);
        }
    }
    None
}

// ============================================================================
// Batched Copy-on-Write Update (Tombstone-Free Deletion + Rebalancing)
// ============================================================================

struct PendingBlocks {
    blocks: HashMap<BlockId, Vec<u8>>,
}

impl PendingBlocks {
    fn new() -> Self {
        Self {
            blocks: HashMap::new(),
        }
    }

    fn stage(&mut self, node: &BTreeNode) -> BlockId {
        let encoded = node.encode();
        let id = BlockId::from_plaintext(&encoded);
        self.blocks.entry(id).or_insert(encoded);
        id
    }

    fn unstage(&mut self, id: &BlockId) {
        self.blocks.remove(id);
    }

    fn into_blocks(self) -> Vec<(BlockId, Vec<u8>)> {
        self.blocks.into_iter().collect()
    }
}

/// Newly staged COW B+Tree pages produced by [`apply_batch_staged`] prior to persistence.
#[derive(Clone, Debug, Default)]
pub struct StagedBatch {
    pub new_root: Option<BlockId>,
    pub new_blocks: Vec<(BlockId, Vec<u8>)>,
}

struct ChildSlot {
    first_key: Option<Vec<u8>>,
    in_mem: Option<BTreeNode>,
    block_id: BlockId,
    is_underfull: bool,
}

/// Applies a sorted batch of mutations (`Some(val)` = upsert, `None` = delete)
/// to `root` in a single bottom-up COW pass and immediately flushes all new pages
/// via `store.put_blocks_batch`.
pub fn apply_batch(
    store: &BlockStore,
    root: Option<BlockId>,
    mutations: &BTreeMap<Vec<u8>, Option<Vec<u8>>>,
) -> Result<Option<BlockId>> {
    let staged = apply_batch_staged(store, root, mutations)?;
    if !staged.new_blocks.is_empty() {
        let payloads: Vec<Vec<u8>> = staged.new_blocks.into_iter().map(|(_, b)| b).collect();
        let _ = store.put_blocks_batch(&payloads)?;
    }
    Ok(staged.new_root)
}

/// Applies a sorted batch of mutations to `root` without flushing newly created
/// pages to disk, returning the new root and staged `(BlockId, plaintext)` pairs
/// so `TofuEngine` can inline them into a single atomic WAL frame.
pub fn apply_batch_staged(
    store: &BlockStore,
    root: Option<BlockId>,
    mutations: &BTreeMap<Vec<u8>, Option<Vec<u8>>>,
) -> Result<StagedBatch> {
    if mutations.is_empty() {
        return Ok(StagedBatch {
            new_root: root,
            new_blocks: Vec::new(),
        });
    }

    let mut pending = PendingBlocks::new();

    let Some(root_id) = root else {
        // Brand-new tree: build bottom-up directly from inserted entries.
        let inserted: Vec<(Vec<u8>, Vec<u8>)> = mutations
            .iter()
            .filter_map(|(k, v)| v.as_ref().map(|val| (k.clone(), val.clone())))
            .collect();
        if inserted.is_empty() {
            return Ok(StagedBatch {
                new_root: None,
                new_blocks: Vec::new(),
            });
        }
        let leaf_slots = build_leaf_slots(inserted, &mut pending);
        let final_root = build_root_from_slots(leaf_slots, 1, &mut pending);
        return Ok(StagedBatch {
            new_root: Some(final_root),
            new_blocks: pending.into_blocks(),
        });
    };

    let batch: Vec<(&[u8], Option<&[u8]>)> = mutations
        .iter()
        .map(|(k, v)| (k.as_slice(), v.as_deref()))
        .collect();

    let root_node = load_node(store, &root_id)?;
    let root_height = match &root_node {
        BTreeNode::Leaf(_) => 0u8,
        BTreeNode::Internal(i) => i.height,
    };

    let mut pieces = apply_node(store, root_node, None, &batch, &mut pending)?;
    if pieces.is_empty() {
        return Ok(StagedBatch {
            new_root: None,
            new_blocks: Vec::new(),
        });
    }

    let final_root = if pieces.len() == 1 {
        // Collapse 1-child internal root(s) so tree height stays minimal.
        let mut slot = pieces.pop().unwrap();
        loop {
            match slot.in_mem {
                Some(BTreeNode::Internal(ref internal)) if internal.children.len() == 1 => {
                    pending.unstage(&slot.block_id);
                    let only_child = internal.children[0];
                    // Load or inspect only_child in case it's also a 1-child internal.
                    let child_node = if let Some(raw) = pending.blocks.get(&only_child) {
                        BTreeNode::decode(raw)?
                    } else {
                        load_node(store, &only_child)?
                    };
                    slot = ChildSlot {
                        first_key: slot.first_key,
                        in_mem: Some(child_node),
                        block_id: only_child,
                        is_underfull: false,
                    };
                }
                _ => break slot.block_id,
            }
        }
    } else {
        build_root_from_slots(pieces, root_height + 1, &mut pending)
    };

    Ok(StagedBatch {
        new_root: Some(final_root),
        new_blocks: pending.into_blocks(),
    })
}

fn apply_node(
    store: &BlockStore,
    node: BTreeNode,
    known_first_key: Option<&[u8]>,
    batch: &[(&[u8], Option<&[u8]>)],
    pending: &mut PendingBlocks,
) -> Result<Vec<ChildSlot>> {
    match node {
        BTreeNode::Leaf(leaf) => {
            let merged = merge_leaf_entries(leaf.entries, batch);
            if merged.is_empty() {
                return Ok(Vec::new());
            }
            Ok(build_leaf_slots(merged, pending))
        }
        BTreeNode::Internal(internal) => {
            let height = internal.height;
            let child_count = internal.children.len();
            let mut slots: Vec<ChildSlot> = Vec::with_capacity(child_count);

            // Partition sorted `batch` across children using separator keys.
            let mut batch_pos = 0usize;
            for i in 0..child_count {
                let next_pos = if i + 1 < child_count {
                    let sep = internal.keys[i].as_slice();
                    let rel = batch[batch_pos..].partition_point(|(k, _)| *k < sep);
                    batch_pos + rel
                } else {
                    batch.len()
                };
                let sub_batch = &batch[batch_pos..next_pos];
                batch_pos = next_pos;

                let child_first_key = if i == 0 {
                    known_first_key.map(|k| k.to_vec())
                } else {
                    Some(internal.keys[i - 1].clone())
                };

                if sub_batch.is_empty() {
                    // Untouched subtree: ZERO disk read, ZERO rewrite!
                    slots.push(ChildSlot {
                        first_key: child_first_key,
                        in_mem: None,
                        block_id: internal.children[i],
                        is_underfull: false,
                    });
                } else {
                    let child_node = load_node(store, &internal.children[i])?;
                    let replaced = apply_node(
                        store,
                        child_node,
                        child_first_key.as_deref(),
                        sub_batch,
                        pending,
                    )?;
                    slots.extend(replaced);
                }
            }

            if slots.is_empty() {
                return Ok(Vec::new());
            }

            // Rebalance any underfull child slots with adjacent siblings.
            rebalance_slots(store, &mut slots, pending)?;

            // Build 1 or more internal pages from the rebalanced slots.
            Ok(build_internal_slots(slots, height, pending))
        }
    }
}

fn merge_leaf_entries(
    existing: Vec<(Vec<u8>, Vec<u8>)>,
    batch: &[(&[u8], Option<&[u8]>)],
) -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut merged = Vec::with_capacity(existing.len() + batch.len());
    let mut e_iter = existing.into_iter().peekable();
    let mut b_idx = 0usize;

    while b_idx < batch.len() {
        let (bk, bv) = batch[b_idx];
        match e_iter.peek() {
            Some((ek, _)) => match ek.as_slice().cmp(bk) {
                Ordering::Less => {
                    merged.push(e_iter.next().unwrap());
                }
                Ordering::Equal => {
                    let _ = e_iter.next();
                    if let Some(val) = bv {
                        merged.push((bk.to_vec(), val.to_vec()));
                    }
                    // If bv is None: tombstone-free true COW deletion!
                    b_idx += 1;
                }
                Ordering::Greater => {
                    if let Some(val) = bv {
                        merged.push((bk.to_vec(), val.to_vec()));
                    }
                    b_idx += 1;
                }
            },
            None => {
                if let Some(val) = bv {
                    merged.push((bk.to_vec(), val.to_vec()));
                }
                b_idx += 1;
            }
        }
    }
    merged.extend(e_iter);
    merged
}

fn build_leaf_slots(entries: Vec<(Vec<u8>, Vec<u8>)>, pending: &mut PendingBlocks) -> Vec<ChildSlot> {
    let total = entries.len();
    if total == 0 {
        return Vec::new();
    }
    if total <= MAX_LEAF_ENTRIES {
        let first_key = entries[0].0.clone();
        let is_underfull = total < MIN_LEAF_ENTRIES;
        let node = BTreeNode::Leaf(LeafNode { entries });
        let id = pending.stage(&node);
        return vec![ChildSlot {
            first_key: Some(first_key),
            in_mem: Some(node),
            block_id: id,
            is_underfull,
        }];
    }

    // Split evenly into chunks of size MIN_LEAF_ENTRIES..=MAX_LEAF_ENTRIES.
    let num_chunks = total.div_ceil(MAX_LEAF_ENTRIES);
    let base_size = total / num_chunks;
    let remainder = total % num_chunks;

    let mut iter = entries.into_iter();
    let mut slots = Vec::with_capacity(num_chunks);
    for idx in 0..num_chunks {
        let chunk_len = base_size + usize::from(idx < remainder);
        let chunk: Vec<(Vec<u8>, Vec<u8>)> = iter.by_ref().take(chunk_len).collect();
        let first_key = chunk[0].0.clone();
        let is_underfull = chunk.len() < MIN_LEAF_ENTRIES;
        let node = BTreeNode::Leaf(LeafNode { entries: chunk });
        let id = pending.stage(&node);
        slots.push(ChildSlot {
            first_key: Some(first_key),
            in_mem: Some(node),
            block_id: id,
            is_underfull,
        });
    }
    slots
}

fn build_internal_slots(
    slots: Vec<ChildSlot>,
    height: u8,
    pending: &mut PendingBlocks,
) -> Vec<ChildSlot> {
    let total = slots.len();
    if total == 0 {
        return Vec::new();
    }
    if total <= MAX_INTERNAL_CHILDREN {
        let first_key = slots[0].first_key.clone();
        let is_underfull = total < MIN_INTERNAL_CHILDREN;
        let mut keys = Vec::with_capacity(total.saturating_sub(1));
        let mut children = Vec::with_capacity(total);
        for (idx, s) in slots.into_iter().enumerate() {
            if idx > 0 {
                keys.push(
                    s.first_key
                        .expect("internal non-zero child must have known separator key"),
                );
            }
            children.push(s.block_id);
        }
        let node = BTreeNode::Internal(InternalNode {
            height,
            keys,
            children,
        });
        let id = pending.stage(&node);
        return vec![ChildSlot {
            first_key,
            in_mem: Some(node),
            block_id: id,
            is_underfull,
        }];
    }

    let num_chunks = total.div_ceil(MAX_INTERNAL_CHILDREN);
    let base_size = total / num_chunks;
    let remainder = total % num_chunks;

    let mut iter = slots.into_iter();
    let mut out = Vec::with_capacity(num_chunks);
    for c_idx in 0..num_chunks {
        let chunk_len = base_size + usize::from(c_idx < remainder);
        let chunk: Vec<ChildSlot> = iter.by_ref().take(chunk_len).collect();
        let first_key = chunk[0].first_key.clone();
        let is_underfull = chunk.len() < MIN_INTERNAL_CHILDREN;
        let mut keys = Vec::with_capacity(chunk.len().saturating_sub(1));
        let mut children = Vec::with_capacity(chunk.len());
        for (i, s) in chunk.into_iter().enumerate() {
            if i > 0 {
                keys.push(
                    s.first_key
                        .expect("internal non-zero child must have known separator key"),
                );
            }
            children.push(s.block_id);
        }
        let node = BTreeNode::Internal(InternalNode {
            height,
            keys,
            children,
        });
        let id = pending.stage(&node);
        out.push(ChildSlot {
            first_key,
            in_mem: Some(node),
            block_id: id,
            is_underfull,
        });
    }
    out
}

fn build_root_from_slots(
    mut slots: Vec<ChildSlot>,
    mut height: u8,
    pending: &mut PendingBlocks,
) -> BlockId {
    while slots.len() > 1 {
        slots = build_internal_slots(slots, height, pending);
        height += 1;
    }
    slots.pop().expect("non-empty root slots").block_id
}

fn load_slot_node(
    store: &BlockStore,
    slot: &mut ChildSlot,
    pending: &PendingBlocks,
) -> Result<BTreeNode> {
    if let Some(node) = slot.in_mem.take() {
        return Ok(node);
    }
    if let Some(raw) = pending.blocks.get(&slot.block_id) {
        return BTreeNode::decode(raw);
    }
    load_node(store, &slot.block_id)
}

fn rebalance_slots(
    store: &BlockStore,
    slots: &mut Vec<ChildSlot>,
    pending: &mut PendingBlocks,
) -> Result<()> {
    let mut idx = 0usize;
    while idx < slots.len() && slots.len() > 1 {
        if !slots[idx].is_underfull {
            idx += 1;
            continue;
        }
        let (left_idx, right_idx) = if idx + 1 < slots.len() {
            (idx, idx + 1)
        } else {
            (idx - 1, idx)
        };

        let left_first_key = slots[left_idx].first_key.clone();
        let right_first_key = slots[right_idx].first_key.clone();
        let left_old_id = slots[left_idx].block_id;
        let right_old_id = slots[right_idx].block_id;

        let left_node = load_slot_node(store, &mut slots[left_idx], pending)?;
        let right_node = load_slot_node(store, &mut slots[right_idx], pending)?;

        // Unstage any freshly created temporary child pages that are about to be replaced.
        pending.unstage(&left_old_id);
        pending.unstage(&right_old_id);

        match (left_node, right_node) {
            (BTreeNode::Leaf(mut left), BTreeNode::Leaf(right)) => {
                left.entries.extend(right.entries);
                let total = left.entries.len();
                if total <= MAX_LEAF_ENTRIES {
                    let fk = left.entries[0].0.clone();
                    let is_underfull = total < MIN_LEAF_ENTRIES;
                    let merged_node = BTreeNode::Leaf(left);
                    let id = pending.stage(&merged_node);
                    slots[left_idx] = ChildSlot {
                        first_key: Some(fk),
                        in_mem: Some(merged_node),
                        block_id: id,
                        is_underfull,
                    };
                    slots.remove(right_idx);
                    idx = left_idx; // Re-check if still underfull with next sibling.
                } else {
                    let mid = total / 2;
                    let right_entries = left.entries.split_off(mid);
                    let l_fk = left.entries[0].0.clone();
                    let r_fk = right_entries[0].0.clone();
                    let l_node = BTreeNode::Leaf(left);
                    let r_node = BTreeNode::Leaf(LeafNode {
                        entries: right_entries,
                    });
                    let l_id = pending.stage(&l_node);
                    let r_id = pending.stage(&r_node);
                    slots[left_idx] = ChildSlot {
                        first_key: Some(l_fk),
                        in_mem: Some(l_node),
                        block_id: l_id,
                        is_underfull: false,
                    };
                    slots[right_idx] = ChildSlot {
                        first_key: Some(r_fk),
                        in_mem: Some(r_node),
                        block_id: r_id,
                        is_underfull: false,
                    };
                    idx = right_idx + 1;
                }
            }
            (BTreeNode::Internal(mut left), BTreeNode::Internal(right)) => {
                let sep = right_first_key
                    .expect("right internal sibling must always have known separator key");
                let h = left.height;
                left.keys.push(sep);
                left.keys.extend(right.keys);
                left.children.extend(right.children);
                let total_children = left.children.len();

                if total_children <= MAX_INTERNAL_CHILDREN {
                    let is_underfull = total_children < MIN_INTERNAL_CHILDREN;
                    let merged_node = BTreeNode::Internal(left);
                    let id = pending.stage(&merged_node);
                    slots[left_idx] = ChildSlot {
                        first_key: left_first_key,
                        in_mem: Some(merged_node),
                        block_id: id,
                        is_underfull,
                    };
                    slots.remove(right_idx);
                    idx = left_idx;
                } else {
                    let mid = total_children / 2;
                    let right_children = left.children.split_off(mid);
                    let mut right_keys_with_sep = left.keys.split_off(mid - 1);
                    let promoted_sep = right_keys_with_sep.remove(0);

                    let l_node = BTreeNode::Internal(left);
                    let r_node = BTreeNode::Internal(InternalNode {
                        height: h,
                        keys: right_keys_with_sep,
                        children: right_children,
                    });
                    let l_id = pending.stage(&l_node);
                    let r_id = pending.stage(&r_node);
                    slots[left_idx] = ChildSlot {
                        first_key: left_first_key,
                        in_mem: Some(l_node),
                        block_id: l_id,
                        is_underfull: false,
                    };
                    slots[right_idx] = ChildSlot {
                        first_key: Some(promoted_sep),
                        in_mem: Some(r_node),
                        block_id: r_id,
                        is_underfull: false,
                    };
                    idx = right_idx + 1;
                }
            }
            _ => {
                return Err(EngineError::Corruption(
                    "B+Tree height mismatch between sibling nodes".into(),
                ));
            }
        }
    }
    Ok(())
}

// ============================================================================
// Structural COW Diff (O(1) Skip on Identical Subtrees Across Heights/Splits)
// ============================================================================

enum CursorFrame {
    Internal {
        node: InternalNode,
        next_child: usize,
        lower_bound: Option<Vec<u8>>,
        upper_bound: Option<Vec<u8>>,
    },
    Leaf {
        node: LeafNode,
        next_entry: usize,
    },
}

enum CursorHead<'a> {
    Subtree {
        block_id: BlockId,
        height: u8,
        lower_bound: Option<&'a [u8]>,
        upper_bound: Option<&'a [u8]>,
    },
    Entry {
        key: &'a [u8],
        value: &'a [u8],
    },
    Done,
}

struct DiffCursor {
    stack: Vec<CursorFrame>,
}

impl DiffCursor {
    fn from_root(store: &BlockStore, root: Option<BlockId>, stats: &mut DiffStats) -> Result<Self> {
        let mut cursor = Self { stack: Vec::new() };
        if let Some(id) = root {
            cursor.push_block(store, id, None, None, stats)?;
        }
        Ok(cursor)
    }

    fn push_block(
        &mut self,
        store: &BlockStore,
        id: BlockId,
        lower_bound: Option<Vec<u8>>,
        upper_bound: Option<Vec<u8>>,
        stats: &mut DiffStats,
    ) -> Result<()> {
        stats.blocks_read += 1;
        match load_node(store, &id)? {
            BTreeNode::Leaf(node) => {
                if !node.entries.is_empty() {
                    self.stack.push(CursorFrame::Leaf {
                        node,
                        next_entry: 0,
                    });
                }
            }
            BTreeNode::Internal(node) => {
                if !node.children.is_empty() {
                    self.stack.push(CursorFrame::Internal {
                        node,
                        next_child: 0,
                        lower_bound,
                        upper_bound,
                    });
                }
            }
        }
        Ok(())
    }

    fn head(&self) -> CursorHead<'_> {
        match self.stack.last() {
            None => CursorHead::Done,
            Some(CursorFrame::Leaf { node, next_entry }) => {
                let (k, v) = &node.entries[*next_entry];
                CursorHead::Entry {
                    key: k.as_slice(),
                    value: v.as_slice(),
                }
            }
            Some(CursorFrame::Internal {
                node,
                next_child,
                lower_bound,
                upper_bound,
            }) => {
                let idx = *next_child;
                let lo = if idx == 0 {
                    lower_bound.as_deref()
                } else {
                    Some(node.keys[idx - 1].as_slice())
                };
                let hi = if idx < node.keys.len() {
                    Some(node.keys[idx].as_slice())
                } else {
                    upper_bound.as_deref()
                };
                CursorHead::Subtree {
                    block_id: node.children[idx],
                    height: node.height - 1,
                    lower_bound: lo,
                    upper_bound: hi,
                }
            }
        }
    }

    /// Skips the current unloaded subtree in O(1) without reading it.
    fn skip_subtree(&mut self) {
        if let Some(CursorFrame::Internal {
            node, next_child, ..
        }) = self.stack.last_mut()
        {
            *next_child += 1;
            if *next_child >= node.children.len() {
                self.stack.pop();
                self.pop_exhausted();
            }
        }
    }

    /// Descends into the current unloaded subtree.
    fn descend(&mut self, store: &BlockStore, stats: &mut DiffStats) -> Result<()> {
        let (child_id, lo, hi) = match self.stack.last_mut() {
            Some(CursorFrame::Internal {
                node,
                next_child,
                lower_bound,
                upper_bound,
            }) => {
                let idx = *next_child;
                let lo = if idx == 0 {
                    lower_bound.clone()
                } else {
                    Some(node.keys[idx - 1].clone())
                };
                let hi = if idx < node.keys.len() {
                    Some(node.keys[idx].clone())
                } else {
                    upper_bound.clone()
                };
                let id = node.children[idx];
                *next_child += 1;
                (id, lo, hi)
            }
            _ => return Ok(()),
        };
        // Pop exhausted internal frame before pushing child to keep stack tight.
        if let Some(CursorFrame::Internal {
            node, next_child, ..
        }) = self.stack.last()
        {
            if *next_child >= node.children.len() {
                self.stack.pop();
            }
        }
        self.push_block(store, child_id, lo, hi, stats)
    }

    /// Advances past the current leaf entry.
    fn advance_entry(&mut self) {
        if let Some(CursorFrame::Leaf { node, next_entry }) = self.stack.last_mut() {
            *next_entry += 1;
            if *next_entry >= node.entries.len() {
                self.stack.pop();
                self.pop_exhausted();
            }
        }
    }

    fn pop_exhausted(&mut self) {
        while let Some(frame) = self.stack.last() {
            let done = match frame {
                CursorFrame::Leaf { node, next_entry } => *next_entry >= node.entries.len(),
                CursorFrame::Internal {
                    node, next_child, ..
                } => *next_child >= node.children.len(),
            };
            if done {
                self.stack.pop();
            } else {
                break;
            }
        }
    }
}

/// Computes the exact sorted key-level diff from `left_root` to `right_root`,
/// skipping every identical subtree (`left_child_id == right_child_id`) in O(1).
pub fn diff_trees(
    store: &BlockStore,
    left_root: Option<BlockId>,
    right_root: Option<BlockId>,
) -> Result<(Vec<TreeDiff>, DiffStats)> {
    let mut stats = DiffStats::default();
    let mut diffs = Vec::new();

    if left_root == right_root {
        if left_root.is_some() {
            stats.subtrees_skipped += 1;
        }
        return Ok((diffs, stats));
    }

    let mut left = DiffCursor::from_root(store, left_root, &mut stats)?;
    let mut right = DiffCursor::from_root(store, right_root, &mut stats)?;

    loop {
        enum Action {
            Done,
            SkipBoth,
            DescendLeft,
            DescendRight,
            DescendBoth,
            EmitRemoved(Vec<u8>, Vec<u8>),
            EmitAdded(Vec<u8>, Vec<u8>),
            EmitModified(Vec<u8>, Vec<u8>, Vec<u8>),
            AdvanceEqual,
        }

        let action = match (left.head(), right.head()) {
            (CursorHead::Done, CursorHead::Done) => Action::Done,
            (CursorHead::Done, CursorHead::Subtree { .. }) => Action::DescendRight,
            (CursorHead::Subtree { .. }, CursorHead::Done) => Action::DescendLeft,
            (CursorHead::Done, CursorHead::Entry { key, value }) => {
                Action::EmitAdded(key.to_vec(), value.to_vec())
            }
            (CursorHead::Entry { key, value }, CursorHead::Done) => {
                Action::EmitRemoved(key.to_vec(), value.to_vec())
            }
            (
                CursorHead::Subtree {
                    block_id: l_id,
                    height: l_h,
                    lower_bound: l_lo,
                    upper_bound: l_hi,
                },
                CursorHead::Subtree {
                    block_id: r_id,
                    height: r_h,
                    lower_bound: r_lo,
                    upper_bound: r_hi,
                },
            ) => {
                if l_id == r_id {
                    Action::SkipBoth
                } else if l_hi.is_some() && r_lo.is_some() && l_hi <= r_lo {
                    Action::DescendLeft
                } else if r_hi.is_some() && l_lo.is_some() && r_hi <= l_lo {
                    Action::DescendRight
                } else if l_h > r_h {
                    Action::DescendLeft
                } else if r_h > l_h {
                    Action::DescendRight
                } else {
                    Action::DescendBoth
                }
            }
            (CursorHead::Subtree { .. }, CursorHead::Entry { .. }) => Action::DescendLeft,
            (CursorHead::Entry { .. }, CursorHead::Subtree { .. }) => Action::DescendRight,
            (
                CursorHead::Entry {
                    key: lk,
                    value: lv,
                },
                CursorHead::Entry {
                    key: rk,
                    value: rv,
                },
            ) => match lk.cmp(rk) {
                Ordering::Less => Action::EmitRemoved(lk.to_vec(), lv.to_vec()),
                Ordering::Greater => Action::EmitAdded(rk.to_vec(), rv.to_vec()),
                Ordering::Equal => {
                    if lv == rv {
                        Action::AdvanceEqual
                    } else {
                        Action::EmitModified(lk.to_vec(), lv.to_vec(), rv.to_vec())
                    }
                }
            },
        };

        match action {
            Action::Done => break,
            Action::SkipBoth => {
                stats.subtrees_skipped += 1;
                left.skip_subtree();
                right.skip_subtree();
            }
            Action::DescendLeft => left.descend(store, &mut stats)?,
            Action::DescendRight => right.descend(store, &mut stats)?,
            Action::DescendBoth => {
                left.descend(store, &mut stats)?;
                right.descend(store, &mut stats)?;
            }
            Action::EmitRemoved(key, old_value) => {
                stats.removed += 1;
                diffs.push(TreeDiff::Removed { key, old_value });
                left.advance_entry();
            }
            Action::EmitAdded(key, value) => {
                stats.added += 1;
                diffs.push(TreeDiff::Added { key, value });
                right.advance_entry();
            }
            Action::EmitModified(key, old_value, new_value) => {
                stats.modified += 1;
                diffs.push(TreeDiff::Modified {
                    key,
                    old_value,
                    new_value,
                });
                left.advance_entry();
                right.advance_entry();
            }
            Action::AdvanceEqual => {
                left.advance_entry();
                right.advance_entry();
            }
        }
    }

    Ok((diffs, stats))
}

// ============================================================================
// 3-Way Structural COW Merge
// ============================================================================

/// Outcome of a staged 3-way COW merge prior to flushing newly created pages.
pub struct StagedMerge {
    pub result: TreeMergeResult,
    pub new_blocks: Vec<(BlockId, Vec<u8>)>,
}

/// Performs a 3-way structural COW merge of `src_root` into `dst_root` relative
/// to their common ancestor `base_root`, resolving conflicts according to `policy`
/// and immediately flushing any newly created pages to `store`.
pub fn merge_trees(
    store: &BlockStore,
    base_root: Option<BlockId>,
    src_root: Option<BlockId>,
    dst_root: Option<BlockId>,
    policy: ConflictPolicy,
) -> Result<TreeMergeResult> {
    let staged = merge_trees_staged(store, base_root, src_root, dst_root, policy)?;
    if !staged.new_blocks.is_empty() {
        let payloads: Vec<Vec<u8>> = staged.new_blocks.into_iter().map(|(_, b)| b).collect();
        let _ = store.put_blocks_batch(&payloads)?;
    }
    Ok(staged.result)
}

/// Performs a 3-way structural COW merge without flushing new pages to disk,
/// returning [`StagedMerge`] for WAL-inline single-fsync commit.
pub fn merge_trees_staged(
    store: &BlockStore,
    base_root: Option<BlockId>,
    src_root: Option<BlockId>,
    dst_root: Option<BlockId>,
    policy: ConflictPolicy,
) -> Result<StagedMerge> {
    // O(1) fast paths when trees are identical or fast-forwardable.
    if src_root == dst_root || base_root == src_root {
        return Ok(StagedMerge {
            result: TreeMergeResult {
                merged_root: dst_root,
                applied_from_src: 0,
                conflicts: Vec::new(),
                aborted: false,
                src_diff_stats: DiffStats {
                    subtrees_skipped: u64::from(src_root.is_some()),
                    ..Default::default()
                },
                dst_diff_stats: DiffStats::default(),
            },
            new_blocks: Vec::new(),
        });
    }
    if base_root == dst_root {
        let (src_diffs, src_diff_stats) = diff_trees(store, base_root, src_root)?;
        return Ok(StagedMerge {
            result: TreeMergeResult {
                merged_root: src_root,
                applied_from_src: src_diffs.len() as u64,
                conflicts: Vec::new(),
                aborted: false,
                src_diff_stats,
                dst_diff_stats: DiffStats {
                    subtrees_skipped: u64::from(dst_root.is_some()),
                    ..Default::default()
                },
            },
            new_blocks: Vec::new(),
        });
    }

    let (src_diffs, src_diff_stats) = diff_trees(store, base_root, src_root)?;
    let (dst_diffs, dst_diff_stats) = diff_trees(store, base_root, dst_root)?;

    // Index destination changes: key -> dst_value (`None` = deleted in dst).
    let mut dst_map: BTreeMap<Vec<u8>, Option<Vec<u8>>> = BTreeMap::new();
    for d in dst_diffs {
        match d {
            TreeDiff::Added { key, value } => {
                dst_map.insert(key, Some(value));
            }
            TreeDiff::Removed { key, .. } => {
                dst_map.insert(key, None);
            }
            TreeDiff::Modified { key, new_value, .. } => {
                dst_map.insert(key, Some(new_value));
            }
        }
    }

    let mut mutations: BTreeMap<Vec<u8>, Option<Vec<u8>>> = BTreeMap::new();
    let mut conflicts: Vec<MergeConflict> = Vec::new();

    for s in src_diffs {
        let (key, base_val, src_val) = match s {
            TreeDiff::Added { key, value } => (key, None, Some(value)),
            TreeDiff::Removed { key, old_value } => (key, Some(old_value), None),
            TreeDiff::Modified {
                key,
                old_value,
                new_value,
            } => (key, Some(old_value), Some(new_value)),
        };

        if let Some(dst_val) = dst_map.get(&key) {
            if dst_val == &src_val {
                // Convergent identical edit in both branches -> no conflict, already in dst.
                continue;
            }
            conflicts.push(MergeConflict {
                key: key.clone(),
                base_value: base_val,
                src_value: src_val.clone(),
                dst_value: dst_val.clone(),
            });
            match policy {
                ConflictPolicy::AbortOnConflict => {}
                ConflictPolicy::SourceWins => {
                    mutations.insert(key, src_val);
                }
                ConflictPolicy::DestinationWins => {}
            }
        } else {
            mutations.insert(key, src_val);
        }
    }

    if policy == ConflictPolicy::AbortOnConflict && !conflicts.is_empty() {
        return Ok(StagedMerge {
            result: TreeMergeResult {
                merged_root: dst_root,
                applied_from_src: 0,
                conflicts,
                aborted: true,
                src_diff_stats,
                dst_diff_stats,
            },
            new_blocks: Vec::new(),
        });
    }

    let applied_from_src = mutations.len() as u64;
    let staged = apply_batch_staged(store, dst_root, &mutations)?;
    Ok(StagedMerge {
        result: TreeMergeResult {
            merged_root: staged.new_root,
            applied_from_src,
            conflicts,
            aborted: false,
            src_diff_stats,
            dst_diff_stats,
        },
        new_blocks: staged.new_blocks,
    })
}

// ============================================================================
// Reachability Traversal & Structural Verification
// ============================================================================

/// Collects every `BlockId` reachable from `root` into `out` (used by GC).
/// Skips subtrees whose `BlockId` is already present in `out` (O(1) DAG dedup!).
pub fn collect_reachable_blocks(
    store: &BlockStore,
    root: Option<BlockId>,
    out: &mut HashSet<BlockId>,
) -> Result<()> {
    let Some(root_id) = root else {
        return Ok(());
    };
    collect_rec(store, root_id, out)
}

fn collect_rec(store: &BlockStore, id: BlockId, out: &mut HashSet<BlockId>) -> Result<()> {
    if !out.insert(id) {
        return Ok(());
    }
    if let BTreeNode::Internal(internal) = load_node(store, &id)? {
        for child in internal.children {
            collect_rec(store, child, out)?;
        }
    }
    Ok(())
}

/// Cryptographically and structurally verifies every node reachable from `root`,
/// bypassing the in-memory block cache so every disk byte is validated.
pub fn verify_tree(
    store: &BlockStore,
    root: Option<BlockId>,
    verified_blocks: &mut HashSet<BlockId>,
) -> Result<TreeVerifyStats> {
    let mut stats = TreeVerifyStats::default();
    let Some(root_id) = root else {
        return Ok(stats);
    };
    let (height, _min_k, _max_k) =
        verify_rec(store, root_id, true, None, None, verified_blocks, &mut stats)?;
    stats.height = height;
    Ok(stats)
}

fn verify_rec(
    store: &BlockStore,
    id: BlockId,
    is_root: bool,
    lower_bound: Option<&[u8]>,
    upper_bound: Option<&[u8]>,
    verified_blocks: &mut HashSet<BlockId>,
    stats: &mut TreeVerifyStats,
) -> Result<(u8, Vec<u8>, Vec<u8>)> {
    let raw = if verified_blocks.insert(id) {
        stats.blocks_verified += 1;
        store.get_block_uncached(&id)?
    } else {
        store.get_block(&id)?
    };
    let node = BTreeNode::decode(&raw)?;
    match node {
        BTreeNode::Leaf(leaf) => {
            if leaf.entries.is_empty() {
                return Err(EngineError::Corruption("empty leaf page in B+Tree".into()));
            }
            if !is_root && leaf.entries.len() < MIN_LEAF_ENTRIES {
                return Err(EngineError::Corruption(format!(
                    "underfull non-root leaf: {} < {MIN_LEAF_ENTRIES}",
                    leaf.entries.len()
                )));
            }
            if leaf.entries.len() > MAX_LEAF_ENTRIES {
                return Err(EngineError::Corruption(format!(
                    "overfull leaf: {} > {MAX_LEAF_ENTRIES}",
                    leaf.entries.len()
                )));
            }
            for w in leaf.entries.windows(2) {
                if w[0].0 >= w[1].0 {
                    return Err(EngineError::Corruption(
                        "leaf keys not strictly sorted".into(),
                    ));
                }
            }
            let min_k = leaf.entries.first().unwrap().0.clone();
            let max_k = leaf.entries.last().unwrap().0.clone();
            if let Some(lo) = lower_bound {
                if min_k.as_slice() < lo {
                    return Err(EngineError::Corruption(
                        "leaf key violates parent lower bound".into(),
                    ));
                }
            }
            if let Some(hi) = upper_bound {
                if max_k.as_slice() >= hi {
                    return Err(EngineError::Corruption(
                        "leaf key violates parent upper bound".into(),
                    ));
                }
            }
            stats.leaf_pages += 1;
            stats.total_keys += leaf.entries.len() as u64;
            Ok((0, min_k, max_k))
        }
        BTreeNode::Internal(internal) => {
            let min_children = if is_root { 2 } else { MIN_INTERNAL_CHILDREN };
            if internal.children.len() < min_children {
                return Err(EngineError::Corruption(format!(
                    "underfull internal page: {} < {min_children}",
                    internal.children.len()
                )));
            }
            if internal.children.len() > MAX_INTERNAL_CHILDREN {
                return Err(EngineError::Corruption(format!(
                    "overfull internal page: {} > {MAX_INTERNAL_CHILDREN}",
                    internal.children.len()
                )));
            }
            if internal.keys.len() + 1 != internal.children.len() {
                return Err(EngineError::Corruption(
                    "internal keys/children count mismatch".into(),
                ));
            }
            for w in internal.keys.windows(2) {
                if w[0] >= w[1] {
                    return Err(EngineError::Corruption(
                        "internal separator keys not strictly sorted".into(),
                    ));
                }
            }
            stats.internal_pages += 1;

            let mut overall_min = None;
            let mut overall_max = None;
            for (i, &child_id) in internal.children.iter().enumerate() {
                let lo = if i == 0 {
                    lower_bound
                } else {
                    Some(internal.keys[i - 1].as_slice())
                };
                let hi = if i < internal.keys.len() {
                    Some(internal.keys[i].as_slice())
                } else {
                    upper_bound
                };
                let (child_h, c_min, c_max) =
                    verify_rec(store, child_id, false, lo, hi, verified_blocks, stats)?;
                if child_h + 1 != internal.height {
                    return Err(EngineError::Corruption(format!(
                        "internal height mismatch: parent {} vs child {child_h}",
                        internal.height
                    )));
                }
                if overall_min.is_none() {
                    overall_min = Some(c_min);
                }
                overall_max = Some(c_max);
            }
            Ok((internal.height, overall_min.unwrap(), overall_max.unwrap()))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;

    use super::*;
    use crate::vfs::DeterministicVfs;

    fn test_store() -> BlockStore {
        let vfs = Arc::new(DeterministicVfs::with_durable_root("/store"));
        BlockStore::open(vfs, Path::new("/store"), None, 16 * 1024 * 1024, None).unwrap()
    }

    #[test]
    fn cow_btree_insert_scan_delete_rebalance_and_collapse() {
        let store = test_store();
        let mut root = None;

        // Insert 2,000 keys (creates height-2 tree with 60+ leaves).
        let mut batch = BTreeMap::new();
        for i in 0..2000u32 {
            let k = format!("key:{i:05}").into_bytes();
            let v = format!("val:{i:05}").into_bytes();
            batch.insert(k, Some(v));
        }
        root = apply_batch(&store, root, &batch).unwrap();

        let mut verified = HashSet::new();
        let stats = verify_tree(&store, root, &mut verified).unwrap();
        assert_eq!(stats.total_keys, 2000);
        assert!(stats.height >= 2);

        // Verify point lookups, prefix scans, range scans.
        assert_eq!(
            get(&store, root, b"key:01234").unwrap(),
            Some(b"val:01234".to_vec())
        );
        let pfx = scan_prefix(&store, root, b"key:005").unwrap();
        assert_eq!(pfx.len(), 100);
        let rng = scan_range(&store, root, Some(b"key:00100"), Some(b"key:00120"), Some(7)).unwrap();
        assert_eq!(rng.len(), 7);
        assert_eq!(rng[0].0, b"key:00100");
        assert_eq!(rng[6].0, b"key:00106");

        // Tombstone-free deletion of 1,990 keys -> must rebalance and collapse cleanly to 1 leaf!
        let mut deletes = BTreeMap::new();
        for i in 0..1990u32 {
            deletes.insert(format!("key:{i:05}").into_bytes(), None);
        }
        let root_after_del = apply_batch(&store, root, &deletes).unwrap();
        verified.clear();
        let stats2 = verify_tree(&store, root_after_del, &mut verified).unwrap();
        assert_eq!(stats2.total_keys, 10);
        assert_eq!(stats2.height, 0);
        assert_eq!(stats2.leaf_pages, 1);

        // Delete remaining 10 keys -> root becomes None!
        let mut final_dels = BTreeMap::new();
        for i in 1990..2000u32 {
            final_dels.insert(format!("key:{i:05}").into_bytes(), None);
        }
        assert_eq!(apply_batch(&store, root_after_del, &final_dels).unwrap(), None);

        // Original `root` snapshot is STILL 100% intact (true COW immutability!).
        assert_eq!(
            get(&store, root, b"key:00001").unwrap(),
            Some(b"val:00001".to_vec())
        );
    }

    #[test]
    fn structural_diff_skips_identical_subtrees_in_o1() {
        let store = test_store();
        let mut initial = BTreeMap::new();
        for i in 0..2000u32 {
            initial.insert(format!("k:{i:05}").into_bytes(), Some(b"orig".to_vec()));
        }
        let left = apply_batch(&store, None, &initial).unwrap();

        // Modify only 2 keys out of 2,000!
        let mut delta = BTreeMap::new();
        delta.insert(b"k:00010".to_vec(), Some(b"changed".to_vec()));
        delta.insert(b"k:01990".to_vec(), None);
        let right = apply_batch(&store, left, &delta).unwrap();

        let (diffs, stats) = diff_trees(&store, left, right).unwrap();
        assert_eq!(diffs.len(), 2);
        assert_eq!(stats.modified, 1);
        assert_eq!(stats.removed, 1);
        assert!(
            stats.subtrees_skipped >= 10,
            "expected structural diff to skip untouched subtrees, got {stats:?}"
        );
        assert!(
            stats.blocks_read < 20,
            "expected O(log N) block reads, got {stats:?}"
        );
    }

    #[test]
    fn three_way_structural_merge_handles_clean_and_conflicting_edits() {
        let store = test_store();
        let mut base_map = BTreeMap::new();
        for i in 0..500u32 {
            base_map.insert(format!("k:{i:04}").into_bytes(), Some(b"base".to_vec()));
        }
        let base = apply_batch(&store, None, &base_map).unwrap();

        // src modifies k:0010, adds k:9999, modifies k:0250 -> "src"
        let mut src_mut = BTreeMap::new();
        src_mut.insert(b"k:0010".to_vec(), Some(b"src-only".to_vec()));
        src_mut.insert(b"k:9999".to_vec(), Some(b"new-from-src".to_vec()));
        src_mut.insert(b"k:0250".to_vec(), Some(b"src-conflict".to_vec()));
        src_mut.insert(b"k:0300".to_vec(), Some(b"same-convergent".to_vec()));
        let src = apply_batch(&store, base, &src_mut).unwrap();

        // dst modifies k:0020, modifies k:0250 -> "dst", modifies k:0300 -> "same-convergent"
        let mut dst_mut = BTreeMap::new();
        dst_mut.insert(b"k:0020".to_vec(), Some(b"dst-only".to_vec()));
        dst_mut.insert(b"k:0250".to_vec(), Some(b"dst-conflict".to_vec()));
        dst_mut.insert(b"k:0300".to_vec(), Some(b"same-convergent".to_vec()));
        let dst = apply_batch(&store, base, &dst_mut).unwrap();

        // AbortOnConflict aborts and preserves dst untouched.
        let abort_res =
            merge_trees(&store, base, src, dst, ConflictPolicy::AbortOnConflict).unwrap();
        assert!(abort_res.aborted);
        assert_eq!(abort_res.merged_root, dst);
        assert_eq!(abort_res.conflicts.len(), 1);
        assert_eq!(abort_res.conflicts[0].key, b"k:0250");

        // SourceWins merges cleanly with src winning k:0250.
        let src_wins = merge_trees(&store, base, src, dst, ConflictPolicy::SourceWins).unwrap();
        assert!(!src_wins.aborted);
        assert_eq!(src_wins.conflicts.len(), 1);
        assert_eq!(
            get(&store, src_wins.merged_root, b"k:0010").unwrap(),
            Some(b"src-only".to_vec())
        );
        assert_eq!(
            get(&store, src_wins.merged_root, b"k:0020").unwrap(),
            Some(b"dst-only".to_vec())
        );
        assert_eq!(
            get(&store, src_wins.merged_root, b"k:0250").unwrap(),
            Some(b"src-conflict".to_vec())
        );
        assert_eq!(
            get(&store, src_wins.merged_root, b"k:9999").unwrap(),
            Some(b"new-from-src".to_vec())
        );

        // DestinationWins keeps dst's k:0250 while still applying non-conflicting src changes!
        let dst_wins =
            merge_trees(&store, base, src, dst, ConflictPolicy::DestinationWins).unwrap();
        assert!(!dst_wins.aborted);
        assert_eq!(
            get(&store, dst_wins.merged_root, b"k:0250").unwrap(),
            Some(b"dst-conflict".to_vec())
        );
        assert_eq!(
            get(&store, dst_wins.merged_root, b"k:9999").unwrap(),
            Some(b"new-from-src".to_vec())
        );
    }
}
