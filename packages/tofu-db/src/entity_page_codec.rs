//! Versioned immutable entity-page encoding and byte-aware page construction.
//!
//! Entry points: Page::{encode,decode,encoded_bytes}, LeafFrame and internal
//! entry sizing. Depends only on the entity types and generated format bounds.
//! Version 1 remains readable; version 2 front-codes sorted keys against the
//! preceding key. Expanded bytes remain independently bounded before allocation.
//! Decoded pages are materialized directly into two flat contiguous boxed
//! slices (`data` + `slots`), checking ordering in the same single pass.

use super::{
    invalid_data, push_u16, read_u16, take, InternalPage, InternalSlot, LeafPage, LeafSlot, Page,
    MAX_ENTITY_INLINE_VALUE_BYTES, MAX_ENTITY_KEY_BYTES, MAX_TREE_DEPTH, PAGE_MAGIC,
    PAGE_MAX_BYTES, PAGE_PACK_TARGET_BYTES, TOMBSTONE_VALUE_LEN,
};
use crate::generated_tofudb_ir::{ENTITY_PAGE_WRITE_VERSION, MAX_ENTITY_PAGE_EXPANDED_BYTES};
use std::io;

const HEADER_BYTES: usize = 16;
const LEAF_ENTRY_BYTES: usize = 15;
const INTERNAL_ENTRY_BYTES: usize = 36;

fn common_prefix(previous: &[u8], key: &[u8]) -> usize {
    let length = previous.len().min(key.len());
    let (previous, key) = (&previous[..length], &key[..length]);
    let mut offset = 0;
    // Sorted keys share long tenant/owner/namespace prefixes; comparing a word
    // at a time keeps front coding off the page-rewrite profile.
    while offset + 8 <= length {
        let left = u64::from_le_bytes([
            previous[offset],
            previous[offset + 1],
            previous[offset + 2],
            previous[offset + 3],
            previous[offset + 4],
            previous[offset + 5],
            previous[offset + 6],
            previous[offset + 7],
        ]);
        let right = u64::from_le_bytes([
            key[offset],
            key[offset + 1],
            key[offset + 2],
            key[offset + 3],
            key[offset + 4],
            key[offset + 5],
            key[offset + 6],
            key[offset + 7],
        ]);
        if left != right {
            return offset + ((left ^ right).trailing_zeros() / 8) as usize;
        }
        offset += 8;
    }
    offset
        + previous[offset..]
            .iter()
            .zip(&key[offset..])
            .take_while(|(left, right)| left == right)
            .count()
}

pub(super) fn internal_entry_bytes(previous: &[u8], key: &[u8]) -> usize {
    INTERNAL_ENTRY_BYTES + key.len() - common_prefix(previous, key)
}

fn header(kind: u8, level: u8, count: usize, capacity: usize) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::with_capacity(capacity);
    bytes.extend_from_slice(PAGE_MAGIC);
    bytes.extend_from_slice(&ENTITY_PAGE_WRITE_VERSION.to_le_bytes());
    bytes.push(kind);
    bytes.push(level);
    push_u16(&mut bytes, count)?;
    Ok(bytes)
}

fn write_key_lengths(bytes: &mut Vec<u8>, previous: &[u8], key: &[u8]) -> io::Result<usize> {
    let prefix = common_prefix(previous, key);
    push_u16(bytes, prefix)?;
    push_u16(bytes, key.len() - prefix)?;
    Ok(prefix)
}

fn key_lengths(
    bytes: &[u8],
    offset: &mut usize,
    previous_len: usize,
    version: u32,
) -> io::Result<(usize, usize)> {
    let prefix = if version == 2 {
        read_u16(bytes, offset)?
    } else {
        0
    };
    let suffix = read_u16(bytes, offset)?;
    if prefix > previous_len || prefix + suffix > MAX_ENTITY_KEY_BYTES + 82 {
        return Err(invalid_data("invalid entity key prefix or expanded length"));
    }
    Ok((prefix, suffix))
}

fn expand_size(expanded: &mut usize, bytes: usize) -> io::Result<()> {
    *expanded = expanded
        .checked_add(bytes)
        .filter(|size| *size <= MAX_ENTITY_PAGE_EXPANDED_BYTES)
        .ok_or_else(|| invalid_data("entity page exceeds expanded byte bound"))?;
    Ok(())
}

impl Page {
    pub(super) fn encoded_bytes(&self) -> io::Result<usize> {
        let mut previous = &[][..];
        let mut encoded = HEADER_BYTES;
        let mut expanded = HEADER_BYTES;
        match self {
            Self::Leaf(leaf) => {
                for (key, _, value) in leaf.iter() {
                    let value_len = value.map_or(0, <[u8]>::len);
                    if key.len() > MAX_ENTITY_KEY_BYTES + 82
                        || value_len > MAX_ENTITY_INLINE_VALUE_BYTES
                    {
                        return Err(invalid_data("unbounded entity leaf entry"));
                    }
                    expand_size(&mut expanded, 13 + key.len() + value_len)?;
                    encoded +=
                        LEAF_ENTRY_BYTES + key.len() - common_prefix(previous, key) + value_len;
                    previous = key;
                }
            }
            Self::Internal(internal) => {
                for index in 0..internal.len() {
                    let key = internal.key_at(index);
                    if key.len() > MAX_ENTITY_KEY_BYTES + 82 {
                        return Err(invalid_data("unbounded entity internal key"));
                    }
                    expand_size(&mut expanded, 34 + key.len())?;
                    encoded += internal_entry_bytes(previous, key);
                    previous = key;
                }
            }
        }
        if encoded > PAGE_MAX_BYTES {
            return Err(invalid_data("entity page exceeds maximum encoding size"));
        }
        Ok(encoded)
    }

    pub(super) fn encode(&self) -> io::Result<Vec<u8>> {
        self.validate()?;
        let size = self.encoded_bytes()?;
        let mut previous = &[][..];
        let mut bytes = match self {
            Self::Leaf(leaf) => header(0, 0, leaf.len(), size)?,
            Self::Internal(internal) => {
                if internal.level == 0 || internal.level as usize > MAX_TREE_DEPTH {
                    return Err(invalid_data("invalid internal entity page level"));
                }
                header(1, internal.level, internal.len(), size)?
            }
        };
        match self {
            Self::Leaf(leaf) => {
                for (key, version, value) in leaf.iter() {
                    let prefix = write_key_lengths(&mut bytes, previous, key)?;
                    push_u16(&mut bytes, value.map_or(0, <[u8]>::len))?;
                    bytes.extend_from_slice(&version.to_le_bytes());
                    bytes.push(u8::from(value.is_none()));
                    bytes.extend_from_slice(&key[prefix..]);
                    if let Some(value) = value {
                        bytes.extend_from_slice(value);
                    }
                    previous = key;
                }
            }
            Self::Internal(internal) => {
                for index in 0..internal.len() {
                    let key = internal.key_at(index);
                    let prefix = write_key_lengths(&mut bytes, previous, key)?;
                    bytes.extend_from_slice(&key[prefix..]);
                    bytes.extend_from_slice(&internal.block_id_at(index).0);
                    previous = key;
                }
            }
        }
        debug_assert_eq!(bytes.len(), size);
        Ok(bytes)
    }

    pub(super) fn decode(bytes: &[u8]) -> io::Result<Self> {
        if bytes.len() < HEADER_BYTES || bytes.len() > PAGE_MAX_BYTES || &bytes[..8] != PAGE_MAGIC {
            return Err(invalid_data("entity page magic mismatch"));
        }
        let version_bytes: [u8; 4] = bytes[8..12]
            .try_into()
            .map_err(|_| invalid_data("entity page version truncated"))?;
        let version = u32::from_le_bytes(version_bytes);
        if !matches!(version, 1 | 2) {
            return Err(invalid_data("unsupported entity page version"));
        }
        let kind = bytes[12];
        let level = bytes[13];
        let count_bytes: [u8; 2] = bytes[14..16]
            .try_into()
            .map_err(|_| invalid_data("entity page count truncated"))?;
        let count = u16::from_le_bytes(count_bytes) as usize;
        // Refuse impossible counts before allocating decoded buffers.
        let minimum_entry = match kind {
            0 => {
                if version == 2 {
                    15
                } else {
                    13
                }
            }
            1 => {
                if version == 2 {
                    36
                } else {
                    34
                }
            }
            _ => 1,
        };
        if count == 0 || count > (bytes.len() - HEADER_BYTES) / minimum_entry {
            return Err(invalid_data("invalid entity page entry count"));
        }
        let mut offset = HEADER_BYTES;
        let mut expanded = HEADER_BYTES;
        let page = match kind {
            0 if level == 0 => {
                let mut data = Vec::with_capacity(bytes.len());
                let mut slots = Vec::with_capacity(count);
                let mut prev_key_start = 0usize;
                let mut prev_key_len = 0usize;
                for index in 0..count {
                    let (prefix, suffix) = key_lengths(bytes, &mut offset, prev_key_len, version)?;
                    let value_len = read_u16(bytes, &mut offset)?;
                    let commit_version_bytes: [u8; 8] = take(bytes, &mut offset, 8)?
                        .try_into()
                        .map_err(|_| invalid_data("entity leaf version truncated"))?;
                    let commit_version = u64::from_le_bytes(commit_version_bytes);
                    let tombstone = take(bytes, &mut offset, 1)?[0];
                    if value_len > MAX_ENTITY_INLINE_VALUE_BYTES || tombstone > 1 {
                        return Err(invalid_data("unbounded entity leaf entry"));
                    }
                    if tombstone == 1 && value_len != 0 {
                        return Err(invalid_data("entity tombstone carries bytes"));
                    }
                    let key_len = prefix + suffix;
                    expand_size(&mut expanded, 13 + key_len + value_len)?;
                    let suffix_bytes = take(bytes, &mut offset, suffix)?;
                    let value_bytes = if tombstone == 1 {
                        &[][..]
                    } else {
                        take(bytes, &mut offset, value_len)?
                    };
                    let key_start = data.len();
                    if prefix > 0 {
                        data.extend_from_within(prev_key_start..prev_key_start + prefix);
                    }
                    data.extend_from_slice(suffix_bytes);
                    let key_end = data.len();
                    if index > 0
                        && data[prev_key_start..prev_key_start + prev_key_len]
                            >= data[key_start..key_end]
                    {
                        return Err(invalid_data("entity leaf keys are empty or unsorted"));
                    }
                    if tombstone == 0 {
                        data.extend_from_slice(value_bytes);
                    }
                    slots.push(LeafSlot {
                        key_offset: key_start as u32,
                        key_len: key_len as u16,
                        value_len: if tombstone == 1 {
                            TOMBSTONE_VALUE_LEN
                        } else {
                            value_len as u16
                        },
                        version: commit_version,
                    });
                    prev_key_start = key_start;
                    prev_key_len = key_len;
                }
                Self::Leaf(LeafPage::from_parts(
                    data.into_boxed_slice(),
                    slots.into_boxed_slice(),
                ))
            }
            1 if level > 0 && level as usize <= MAX_TREE_DEPTH => {
                let mut data = Vec::with_capacity(bytes.len());
                let mut slots = Vec::with_capacity(count);
                let mut prev_key_start = 0usize;
                let mut prev_key_len = 0usize;
                for index in 0..count {
                    let (prefix, suffix) = key_lengths(bytes, &mut offset, prev_key_len, version)?;
                    let key_len = prefix + suffix;
                    expand_size(&mut expanded, 34 + key_len)?;
                    let suffix_bytes = take(bytes, &mut offset, suffix)?;
                    let block_id_bytes: [u8; 32] = take(bytes, &mut offset, 32)?
                        .try_into()
                        .map_err(|_| invalid_data("entity internal block id truncated"))?;
                    let block_id = super::BlockId(block_id_bytes);
                    let key_start = data.len();
                    if prefix > 0 {
                        data.extend_from_within(prev_key_start..prev_key_start + prefix);
                    }
                    data.extend_from_slice(suffix_bytes);
                    let key_end = data.len();
                    if index > 0
                        && data[prev_key_start..prev_key_start + prev_key_len]
                            >= data[key_start..key_end]
                    {
                        return Err(invalid_data("entity children are empty or unsorted"));
                    }
                    slots.push(InternalSlot {
                        key_offset: key_start as u32,
                        key_len: key_len as u16,
                        block_id,
                    });
                    prev_key_start = key_start;
                    prev_key_len = key_len;
                }
                Self::Internal(InternalPage::from_parts(
                    level,
                    data.into_boxed_slice(),
                    slots.into_boxed_slice(),
                ))
            }
            _ => return Err(invalid_data("invalid entity page kind or level")),
        };
        if offset != bytes.len() {
            return Err(invalid_data("entity page has trailing bytes"));
        }
        Ok(page)
    }
}

/// One adjacent modified leaf run. Both physical and expanded sizes participate
/// in splitting, so prefix compression cannot create an unbounded decode/cache.
pub(super) struct LeafFrame {
    bytes: Vec<u8>,
    entries: usize,
    first_key: Vec<u8>,
    previous_key: Vec<u8>,
    expanded_bytes: usize,
}

impl LeafFrame {
    pub(super) fn new() -> Self {
        let mut bytes = Vec::with_capacity(256);
        bytes.extend_from_slice(PAGE_MAGIC);
        bytes.extend_from_slice(&ENTITY_PAGE_WRITE_VERSION.to_le_bytes());
        bytes.push(0);
        bytes.push(0);
        bytes.extend_from_slice(&0u16.to_le_bytes());
        Self {
            bytes,
            entries: 0,
            first_key: Vec::new(),
            previous_key: Vec::new(),
            expanded_bytes: HEADER_BYTES,
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.entries == 0
    }

    pub(super) fn would_overflow(&self, key: &[u8], value: Option<&[u8]>) -> bool {
        let value_len = value.map_or(0, <[u8]>::len);
        !self.is_empty()
            && (self.bytes.len() + LEAF_ENTRY_BYTES + key.len()
                - common_prefix(&self.previous_key, key)
                + value_len
                > PAGE_PACK_TARGET_BYTES
                || self.expanded_bytes + 13 + key.len() + value_len
                    > MAX_ENTITY_PAGE_EXPANDED_BYTES)
    }

    pub(super) fn push(
        &mut self,
        key: &[u8],
        version: u64,
        value: Option<&[u8]>,
    ) -> io::Result<()> {
        let value_len = value.map_or(0, <[u8]>::len);
        if key.len() > MAX_ENTITY_KEY_BYTES + 82 || value_len > MAX_ENTITY_INLINE_VALUE_BYTES {
            return Err(invalid_data("unbounded entity leaf entry"));
        }
        if self.entries > 0 && self.previous_key.as_slice() >= key {
            return Err(invalid_data("entity leaf frame keys are unsorted"));
        }
        expand_size(&mut self.expanded_bytes, 13 + key.len() + value_len)?;
        if self.is_empty() {
            self.first_key.extend_from_slice(key);
        }
        let prefix = write_key_lengths(&mut self.bytes, &self.previous_key, key)?;
        push_u16(&mut self.bytes, value_len)?;
        self.bytes.extend_from_slice(&version.to_le_bytes());
        self.bytes.push(u8::from(value.is_none()));
        self.bytes.extend_from_slice(&key[prefix..]);
        if let Some(value) = value {
            self.bytes.extend_from_slice(value);
        }
        if self.bytes.len() > PAGE_MAX_BYTES {
            return Err(invalid_data("entity page exceeds maximum after split"));
        }
        self.previous_key.clear();
        self.previous_key.extend_from_slice(key);
        self.entries += 1;
        Ok(())
    }

    pub(super) fn finish(&mut self) -> Option<(Vec<u8>, Vec<u8>)> {
        if self.is_empty() {
            return None;
        }
        let mut frame = std::mem::replace(self, Self::new());
        frame.bytes[14..16].copy_from_slice(&(frame.entries as u16).to_le_bytes());
        // Vec growth while constructing a leaf is temporary; pending storage
        // retains exactly the final page rather than its spare capacity.
        let bytes = frame.bytes.into_boxed_slice().into_vec();
        Some((frame.first_key, bytes))
    }
}

#[cfg(test)]
#[path = "entity_page_codec_tests.rs"]
mod tests;
