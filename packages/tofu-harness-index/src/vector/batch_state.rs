use std::collections::{HashMap, HashSet};

use crate::kv::{KvRead, KvWrite};
use crate::IndexError;

use super::distance::{
    metric_distance, sq8_distance, sq8_pair_distance, stored_distance, stored_pair_distance, sum_u8,
};
use super::quantization::{
    decode_neighbors_into, decode_stored_vector, encode_neighbors, QuantizedVector, QueryVector,
    Sq8Params, StoredVector,
};
use super::schema::{DistanceMetric, KeyScratch, VectorQuantization, HNSW_M, HNSW_M_MAX0};

/// Contiguous vector storage slab used across an entire
/// [`super::VectorIndex::upsert_vectors_batch_validated`] call so HNSW graph construction and
/// Algorithm-4 heuristic pruning run over L1/L2-resident slices.
pub(super) enum BatchVecSlab {
    Fp32 {
        norms: Vec<f32>,
        data: Vec<f32>,
    },
    Sq8 {
        params: Vec<Sq8Params>,
        code_sums: Vec<u32>,
        codes: Vec<u8>,
    },
    Mixed {
        vectors: Vec<Option<StoredVector>>,
    },
}

impl BatchVecSlab {
    fn new(quantization: VectorQuantization, dim: usize, reserve_nodes: usize) -> Self {
        match quantization {
            VectorQuantization::Fp32 => Self::Fp32 {
                norms: Vec::with_capacity(reserve_nodes),
                data: Vec::with_capacity(reserve_nodes.saturating_mul(dim)),
            },
            VectorQuantization::Sq8 => Self::Sq8 {
                params: Vec::with_capacity(reserve_nodes),
                code_sums: Vec::with_capacity(reserve_nodes),
                codes: Vec::with_capacity(reserve_nodes.saturating_mul(dim)),
            },
        }
    }

    fn convert_to_mixed(&mut self, present: &[bool], dim: usize) -> &mut Vec<Option<StoredVector>> {
        let prev = std::mem::replace(
            self,
            Self::Mixed {
                vectors: Vec::new(),
            },
        );
        let vectors = match prev {
            Self::Mixed { vectors } => vectors,
            Self::Fp32 { norms, data } => {
                let mut out = Vec::with_capacity(norms.len() + 1);
                for (i, &is_present) in present.iter().enumerate() {
                    if is_present {
                        out.push(Some(StoredVector::Fp32 {
                            norm: norms[i],
                            values: data[i * dim..(i + 1) * dim].to_vec(),
                        }));
                    } else {
                        out.push(None);
                    }
                }
                out
            }
            Self::Sq8 {
                params,
                code_sums,
                codes,
            } => {
                let mut out = Vec::with_capacity(params.len() + 1);
                for (i, &is_present) in present.iter().enumerate() {
                    if is_present {
                        out.push(Some(StoredVector::Sq8 {
                            params: params[i],
                            code_sum: code_sums[i],
                            codes: codes[i * dim..(i + 1) * dim].to_vec(),
                        }));
                    } else {
                        out.push(None);
                    }
                }
                out
            }
        };
        *self = Self::Mixed { vectors };
        match self {
            Self::Mixed { vectors } => vectors,
            _ => unreachable!(),
        }
    }

    fn push_absent(&mut self, dim: usize) {
        match self {
            Self::Fp32 { norms, data } => {
                norms.push(0.0);
                data.resize(data.len() + dim, 0.0);
            }
            Self::Sq8 {
                params,
                code_sums,
                codes,
            } => {
                params.push(Sq8Params {
                    min_val: 0.0,
                    scale: 0.0,
                    norm: 0.0,
                });
                code_sums.push(0);
                codes.resize(codes.len() + dim, 0);
            }
            Self::Mixed { vectors } => {
                vectors.push(None);
            }
        }
    }

    fn push_fp32(&mut self, present: &[bool], dim: usize, norm: f32, values: &[f32]) {
        match self {
            Self::Fp32 { norms, data } => {
                norms.push(norm);
                data.extend_from_slice(values);
            }
            _ => {
                let vectors = self.convert_to_mixed(present, dim);
                vectors.push(Some(StoredVector::Fp32 {
                    norm,
                    values: values.to_vec(),
                }));
            }
        }
    }

    fn push_sq8(&mut self, present: &[bool], dim: usize, p: Sq8Params, code_sum: u32, c: &[u8]) {
        match self {
            Self::Sq8 {
                params,
                code_sums,
                codes,
            } => {
                params.push(p);
                code_sums.push(code_sum);
                codes.extend_from_slice(c);
            }
            _ => {
                let vectors = self.convert_to_mixed(present, dim);
                vectors.push(Some(StoredVector::Sq8 {
                    params: p,
                    code_sum,
                    codes: c.to_vec(),
                }));
            }
        }
    }

    fn push_stored(&mut self, present: &[bool], dim: usize, stored: StoredVector) {
        match (self, stored) {
            (Self::Fp32 { norms, data }, StoredVector::Fp32 { norm, values }) => {
                norms.push(norm);
                data.extend_from_slice(&values);
            }
            (
                Self::Sq8 {
                    params,
                    code_sums,
                    codes,
                },
                StoredVector::Sq8 {
                    params: p,
                    code_sum,
                    codes: c,
                },
            ) => {
                params.push(p);
                code_sums.push(code_sum);
                codes.extend_from_slice(&c);
            }
            (this, other) => {
                let vectors = this.convert_to_mixed(present, dim);
                vectors.push(Some(other));
            }
        }
    }

    #[inline]
    pub(super) fn distance_to_query(
        &self,
        metric: DistanceMetric,
        dim: usize,
        qv: &QueryVector<'_>,
        slot: usize,
    ) -> f32 {
        match self {
            Self::Fp32 { norms, data } => {
                let start = slot * dim;
                metric_distance(
                    metric,
                    qv.values,
                    qv.norm,
                    &data[start..start + dim],
                    norms[slot],
                )
            }
            Self::Sq8 { params, codes, .. } => {
                let start = slot * dim;
                sq8_distance(metric, qv, params[slot], &codes[start..start + dim])
            }
            Self::Mixed { vectors } => {
                let stored = vectors[slot]
                    .as_ref()
                    .expect("present slot must hold vector");
                stored_distance(metric, qv, stored)
            }
        }
    }

    #[inline]
    pub(super) fn pair_distance(
        &self,
        metric: DistanceMetric,
        dim: usize,
        a: usize,
        b: usize,
    ) -> f32 {
        match self {
            Self::Fp32 { norms, data } => {
                let sa = a * dim;
                let sb = b * dim;
                metric_distance(
                    metric,
                    &data[sa..sa + dim],
                    norms[a],
                    &data[sb..sb + dim],
                    norms[b],
                )
            }
            Self::Sq8 {
                params,
                code_sums,
                codes,
            } => {
                let sa = a * dim;
                let sb = b * dim;
                sq8_pair_distance(
                    metric,
                    params[a],
                    code_sums[a],
                    &codes[sa..sa + dim],
                    params[b],
                    code_sums[b],
                    &codes[sb..sb + dim],
                )
            }
            Self::Mixed { vectors } => {
                let va = vectors[a].as_ref().expect("present slot must hold vector");
                let vb = vectors[b].as_ref().expect("present slot must hold vector");
                stored_pair_distance(metric, va, vb)
            }
        }
    }
}

/// Reusable scratch buffers for batch HNSW pruning with dense slot indices.
pub(super) struct BatchPruneScratch {
    pub(super) scored: Vec<(f32, u64, u32)>,
    pub(super) selected: Vec<(f32, u64, u32)>,
    pub(super) discarded: Vec<(f32, u64, u32)>,
}

impl BatchPruneScratch {
    pub(super) fn new() -> Self {
        Self {
            scored: Vec::with_capacity(HNSW_M_MAX0 + 1),
            selected: Vec::with_capacity(HNSW_M_MAX0),
            discarded: Vec::with_capacity(HNSW_M_MAX0),
        }
    }
}

/// In-memory working graph + contiguous vector slab reused across an entire batch insert so
/// HNSW search, heuristic pruning, and bidirectional linking run directly in RAM and flush
/// each dirty `vnode` KV entry at most ONCE at batch end.
pub(super) struct BatchVectorState {
    pub(super) dim: usize,
    pub(super) slab: BatchVecSlab,
    pub(super) present: Vec<bool>,
    slot_to_id: Vec<u64>,
    fast_base_id: u64,
    fast_slots: Vec<u32>,
    id_to_slot: HashMap<u64, u32>,
    l0_adj: Vec<Option<Vec<u64>>>,
    l0_dirty: Vec<bool>,
    dirty_l0_slots: Vec<u32>,
    upper_adj: HashMap<(u64, u8), Vec<u64>>,
    dirty_upper: HashSet<(u64, u8)>,
    pub(super) visited_stamps: Vec<u32>,
    visited_stamp: u32,
    pub(super) seen_stamps: Vec<u32>,
    seen_stamp: u32,
}

impl BatchVectorState {
    pub(super) fn new(
        dim: usize,
        quantization: VectorQuantization,
        fast_base_id: u64,
        reserve_nodes: usize,
    ) -> Self {
        Self {
            dim,
            slab: BatchVecSlab::new(quantization, dim, reserve_nodes),
            present: Vec::with_capacity(reserve_nodes),
            slot_to_id: Vec::with_capacity(reserve_nodes),
            fast_base_id,
            fast_slots: Vec::with_capacity(reserve_nodes),
            id_to_slot: HashMap::new(),
            l0_adj: Vec::with_capacity(reserve_nodes),
            l0_dirty: Vec::with_capacity(reserve_nodes),
            dirty_l0_slots: Vec::with_capacity(reserve_nodes),
            upper_adj: HashMap::new(),
            dirty_upper: HashSet::new(),
            visited_stamps: Vec::with_capacity(reserve_nodes),
            visited_stamp: 0,
            seen_stamps: Vec::with_capacity(reserve_nodes),
            seen_stamp: 0,
        }
    }

    #[inline]
    fn lookup_slot(&self, id: u64) -> Option<u32> {
        if let Some(delta) = id.checked_sub(self.fast_base_id) {
            if let Ok(idx) = usize::try_from(delta) {
                if let Some(&slot) = self.fast_slots.get(idx) {
                    return (slot != u32::MAX).then_some(slot);
                }
            }
        }
        self.id_to_slot.get(&id).copied()
    }

    fn register_slot(&mut self, id: u64, slot: u32) {
        if id == self.fast_base_id.wrapping_add(self.fast_slots.len() as u64) {
            self.fast_slots.push(slot);
        } else {
            self.id_to_slot.insert(id, slot);
        }
    }

    fn push_slot_meta(&mut self, id: u64, is_present: bool) -> Result<u32, IndexError> {
        let slot = u32::try_from(self.present.len()).map_err(|_| {
            IndexError::Codec("batch vector slot count exceeds u32::MAX".to_string())
        })?;
        self.present.push(is_present);
        self.slot_to_id.push(id);
        self.l0_adj.push(None);
        self.l0_dirty.push(false);
        self.visited_stamps.push(0);
        self.seen_stamps.push(0);
        self.register_slot(id, slot);
        Ok(slot)
    }

    pub(super) fn insert_fresh_fp32(
        &mut self,
        id: u64,
        norm: f32,
        values: &[f32],
    ) -> Result<u32, IndexError> {
        self.slab.push_fp32(&self.present, self.dim, norm, values);
        self.push_slot_meta(id, true)
    }

    pub(super) fn insert_fresh_sq8(
        &mut self,
        id: u64,
        qv: &QuantizedVector,
    ) -> Result<u32, IndexError> {
        let params = Sq8Params {
            min_val: qv.min_val,
            scale: qv.scale,
            norm: qv.norm,
        };
        let code_sum = sum_u8(&qv.codes);
        self.slab
            .push_sq8(&self.present, self.dim, params, code_sum, &qv.codes);
        self.push_slot_meta(id, true)
    }

    #[inline]
    pub(super) fn ensure_slot_loaded<K: KvRead + ?Sized>(
        &mut self,
        kv: &K,
        scratch: &mut KeyScratch,
        id: u64,
    ) -> Result<u32, IndexError> {
        if let Some(slot) = self.lookup_slot(id) {
            return Ok(slot);
        }
        self.load_slot_from_kv(kv, scratch, id)
    }

    #[cold]
    #[inline(never)]
    fn load_slot_from_kv<K: KvRead + ?Sized>(
        &mut self,
        kv: &K,
        scratch: &mut KeyScratch,
        id: u64,
    ) -> Result<u32, IndexError> {
        let mut decoded: Option<StoredVector> = None;
        let dim = self.dim;
        kv.get_with(scratch.vvec_key(id), &mut |bytes| {
            decoded = Some(decode_stored_vector(bytes, dim)?);
            Ok(())
        })?;
        match decoded {
            Some(stored) => {
                self.slab.push_stored(&self.present, self.dim, stored);
                self.push_slot_meta(id, true)
            }
            None => {
                self.slab.push_absent(self.dim);
                self.push_slot_meta(id, false)
            }
        }
    }

    #[inline]
    pub(super) fn next_visited_stamp(&mut self) -> u32 {
        self.visited_stamp = self.visited_stamp.wrapping_add(1);
        if self.visited_stamp == 0 {
            self.visited_stamps.fill(0);
            self.visited_stamp = 1;
        }
        self.visited_stamp
    }

    #[inline]
    pub(super) fn next_seen_stamp(&mut self) -> u32 {
        self.seen_stamp = self.seen_stamp.wrapping_add(1);
        if self.seen_stamp == 0 {
            self.seen_stamps.fill(0);
            self.seen_stamp = 1;
        }
        self.seen_stamp
    }

    #[inline]
    pub(super) fn try_append_neighbor_in_place(
        &mut self,
        slot: u32,
        id: u64,
        level: u8,
        new_id: u64,
        m_max: usize,
    ) -> Option<bool> {
        if level == 0 {
            let idx = slot as usize;
            let links = self.l0_adj[idx].as_mut()?;
            if links.contains(&new_id) {
                return Some(true);
            }
            if links.len() < m_max {
                links.push(new_id);
                if !self.l0_dirty[idx] {
                    self.l0_dirty[idx] = true;
                    self.dirty_l0_slots.push(slot);
                }
                return Some(true);
            }
            Some(false)
        } else {
            let links = self.upper_adj.get_mut(&(id, level))?;
            if links.contains(&new_id) {
                return Some(true);
            }
            if links.len() < m_max {
                links.push(new_id);
                self.dirty_upper.insert((id, level));
                return Some(true);
            }
            Some(false)
        }
    }

    pub(super) fn read_neighbors_into<K: KvRead + ?Sized>(
        &mut self,
        kv: &K,
        scratch: &mut KeyScratch,
        id: u64,
        level: u8,
        out: &mut Vec<u64>,
    ) -> Result<(), IndexError> {
        out.clear();
        if level == 0 {
            let slot = self.ensure_slot_loaded(kv, scratch, id)? as usize;
            if let Some(ref cached) = self.l0_adj[slot] {
                out.extend_from_slice(cached);
                return Ok(());
            }
            let mut loaded = Vec::new();
            kv.get_with(scratch.vnode_key(id, 0), &mut |bytes| {
                decode_neighbors_into(bytes, &mut loaded)
            })?;
            out.extend_from_slice(&loaded);
            self.l0_adj[slot] = Some(loaded);
            Ok(())
        } else {
            if let Some(cached) = self.upper_adj.get(&(id, level)) {
                out.extend_from_slice(cached);
                return Ok(());
            }
            let mut loaded = Vec::new();
            kv.get_with(scratch.vnode_key(id, level), &mut |bytes| {
                decode_neighbors_into(bytes, &mut loaded)
            })?;
            out.extend_from_slice(&loaded);
            self.upper_adj.insert((id, level), loaded);
            Ok(())
        }
    }

    pub(super) fn set_neighbors(&mut self, slot: u32, id: u64, level: u8, neighbors: Vec<u64>) {
        if level == 0 {
            let idx = slot as usize;
            if let Some(ref mut existing) = self.l0_adj[idx] {
                existing.clear();
                existing.extend_from_slice(&neighbors);
            } else {
                let mut buf = Vec::with_capacity(HNSW_M_MAX0.max(neighbors.len()));
                buf.extend_from_slice(&neighbors);
                self.l0_adj[idx] = Some(buf);
            }
            if !self.l0_dirty[idx] {
                self.l0_dirty[idx] = true;
                self.dirty_l0_slots.push(slot);
            }
        } else {
            self.upper_adj.insert((id, level), neighbors);
            self.dirty_upper.insert((id, level));
        }
    }

    pub(super) fn set_neighbors_from_slice(
        &mut self,
        slot: u32,
        id: u64,
        level: u8,
        neighbors: &[u64],
    ) {
        if level == 0 {
            let idx = slot as usize;
            if let Some(ref mut existing) = self.l0_adj[idx] {
                existing.clear();
                existing.extend_from_slice(neighbors);
            } else {
                let mut buf = Vec::with_capacity(HNSW_M_MAX0.max(neighbors.len()));
                buf.extend_from_slice(neighbors);
                self.l0_adj[idx] = Some(buf);
            }
            if !self.l0_dirty[idx] {
                self.l0_dirty[idx] = true;
                self.dirty_l0_slots.push(slot);
            }
        } else {
            let entry = self
                .upper_adj
                .entry((id, level))
                .or_insert_with(|| Vec::with_capacity(HNSW_M.max(neighbors.len())));
            entry.clear();
            entry.extend_from_slice(neighbors);
            self.dirty_upper.insert((id, level));
        }
    }

    pub(super) fn flush_dirty<K: KvWrite + ?Sized>(
        &mut self,
        kv: &mut K,
        scratch: &mut KeyScratch,
    ) -> Result<(), IndexError> {
        for slot in self.dirty_l0_slots.drain(..) {
            let idx = slot as usize;
            self.l0_dirty[idx] = false;
            let id = self.slot_to_id[idx];
            if let Some(ref links) = self.l0_adj[idx] {
                kv.put(scratch.vnode_key(id, 0).to_vec(), encode_neighbors(links))?;
            }
        }
        for (id, lc) in self.dirty_upper.drain() {
            if let Some(links) = self.upper_adj.get(&(id, lc)) {
                kv.put(scratch.vnode_key(id, lc).to_vec(), encode_neighbors(links))?;
            }
        }
        Ok(())
    }

    /// Invalidates cached adjacency lists and tombstones `del_id` after an in-batch
    /// `delete_vector` repaired neighbor edges in KV, while keeping surviving vectors in RAM.
    pub(super) fn invalidate_after_delete(&mut self, del_id: Option<u64>) {
        if let Some(id) = del_id {
            if let Some(slot) = self.lookup_slot(id) {
                self.present[slot as usize] = false;
            }
        }
        self.l0_adj.fill(None);
        self.l0_dirty.fill(false);
        self.dirty_l0_slots.clear();
        self.upper_adj.clear();
        self.dirty_upper.clear();
    }
}
