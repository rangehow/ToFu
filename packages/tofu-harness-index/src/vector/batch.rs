use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashSet};

use crate::kv::{KvRead, KvWrite};
use crate::IndexError;

use super::batch_state::{BatchPruneScratch, BatchVecSlab, BatchVectorState};
use super::distance::{cosine_distance_lt_exact, dot_product, l2_squared, sq8_pair_distance};
use super::hnsw::{max_links_for_level, MaxCand, MinCand};
use super::index::VectorIndex;
use super::quantization::{decode_u64_le, encode_fp32_vector, QuantizedVector, QueryVector};
use super::schema::{
    DistanceMetric, KeyScratch, VectorIndexMeta, VectorQuantization, HNSW_EF_CONSTRUCTION,
    HNSW_M_MAX0,
};

impl VectorIndex {
    /// Batch-upserts (or removes when `embedding` is `None`) pre-validated documents,
    /// reusing ONE contiguous [`BatchVecSlab`], in-memory HNSW adjacency lists, and
    /// stamp-array visited tracking across the entire batch, flushing each dirty `vnode`
    /// and `vmeta` entry ONCE at batch end.
    ///
    /// Produces 100% bit-for-bit identical KV state to sequential `upsert_vector` /
    /// `delete_vector` calls.
    pub(crate) fn upsert_vectors_batch_validated<K: KvWrite + ?Sized>(
        &self,
        kv: &mut K,
        docs: &[crate::hybrid::HybridDoc],
        initial_meta: Option<VectorIndexMeta>,
    ) -> Result<(), IndexError> {
        if docs.is_empty() {
            return Ok(());
        }

        let mut meta_opt = initial_meta;
        let mut initial_empty = meta_opt.is_none_or(|m| m.count == 0);
        let mut seen_in_batch: HashSet<&str> = if initial_empty {
            HashSet::with_capacity(docs.len())
        } else {
            HashSet::new()
        };
        let mut scratch = KeyScratch::new(&self.scope);
        let mut state_opt: Option<BatchVectorState> = None;
        let mut meta_dirty = false;

        let mut neighbors_buf: Vec<u64> = Vec::with_capacity(HNSW_M_MAX0 + 1);
        let mut selected_neighbors: Vec<u64> = Vec::with_capacity(HNSW_M_MAX0);
        let mut pruned_buf: Vec<u64> = Vec::with_capacity(HNSW_M_MAX0);
        let mut layer_candidates: Vec<(f32, u64)> = Vec::with_capacity(HNSW_EF_CONSTRUCTION);
        let mut search_candidates: BinaryHeap<MinCand> =
            BinaryHeap::with_capacity(HNSW_EF_CONSTRUCTION.saturating_mul(2));
        let mut search_results: BinaryHeap<MaxCand> =
            BinaryHeap::with_capacity(HNSW_EF_CONSTRUCTION + 1);
        let mut prune_scratch = BatchPruneScratch::new();

        for doc in docs {
            let doc_id = doc.id.as_str();
            let Some(ref vector) = doc.embedding else {
                if initial_empty && !seen_in_batch.contains(doc_id) {
                    continue;
                }
                let vid_key = self.vid_key(doc_id);
                let mut existing_id = None;
                kv.get_with(&vid_key, &mut |bytes| {
                    existing_id = Some(decode_u64_le(bytes, "vid")?);
                    Ok(())
                })?;
                if existing_id.is_some() {
                    if let Some(ref mut state) = state_opt {
                        state.flush_dirty(kv, &mut scratch)?;
                    }
                    if meta_dirty {
                        if let Some(meta) = meta_opt {
                            kv.put(self.vmeta_key(), meta.encode())?;
                        }
                        meta_dirty = false;
                    }
                    self.delete_vector(kv, doc_id)?;
                    meta_opt = self.metadata(kv)?;
                    if meta_opt.is_none_or(|m| m.count == 0) {
                        initial_empty = true;
                        seen_in_batch.clear();
                        state_opt = None;
                    } else if let Some(ref mut state) = state_opt {
                        state.invalidate_after_delete(existing_id);
                    }
                }
                continue;
            };

            let dim = u32::try_from(vector.len()).map_err(|_| {
                IndexError::InvalidVector("vector length exceeds u32::MAX".to_string())
            })?;
            let vid_key = self.vid_key(doc_id);

            let existing_id = if initial_empty && seen_in_batch.insert(doc_id) {
                None
            } else {
                let mut found = None;
                kv.get_with(&vid_key, &mut |bytes| {
                    found = Some(decode_u64_le(bytes, "vid")?);
                    Ok(())
                })?;
                found
            };

            if existing_id.is_some() {
                let prev_next = meta_opt.map(|m| m.next_internal_id);
                if let Some(ref mut state) = state_opt {
                    state.flush_dirty(kv, &mut scratch)?;
                }
                if meta_dirty {
                    if let Some(meta) = meta_opt {
                        kv.put(self.vmeta_key(), meta.encode())?;
                    }
                }
                self.delete_vector(kv, doc_id)?;
                meta_opt = match self.metadata(kv)? {
                    Some(m) => Some(m),
                    None => Some(VectorIndexMeta {
                        dim,
                        metric: self.metric,
                        entry_point: None,
                        max_level: 0,
                        next_internal_id: prev_next.unwrap_or(1),
                        count: 0,
                        quantization: self.quantization,
                    }),
                };
                if let Some(ref mut state) = state_opt {
                    state.invalidate_after_delete(existing_id);
                }
            }

            let meta = meta_opt.get_or_insert(VectorIndexMeta {
                dim,
                metric: self.metric,
                entry_point: None,
                max_level: 0,
                next_internal_id: 1,
                count: 0,
                quantization: self.quantization,
            });
            meta.quantization = self.quantization;

            let new_id = meta.next_internal_id;
            meta.next_internal_id = meta.next_internal_id.checked_add(1).ok_or_else(|| {
                IndexError::Codec("vector internal ID counter overflow".to_string())
            })?;

            let node_level = Self::level_for_doc_id(doc_id);
            let qv = QueryVector::new(vector);
            let state = state_opt.get_or_insert_with(|| {
                BatchVectorState::new(meta.dim as usize, self.quantization, new_id, docs.len())
            });

            let (encoded_vec, new_slot) = match self.quantization {
                VectorQuantization::Fp32 => {
                    let bytes = encode_fp32_vector(qv.norm, vector);
                    let slot = state.insert_fresh_fp32(new_id, qv.norm, vector)?;
                    (bytes, slot)
                }
                VectorQuantization::Sq8 => {
                    let quantized = QuantizedVector::from_validated(vector, qv.norm);
                    let bytes = quantized.to_bytes();
                    let slot = state.insert_fresh_sq8(new_id, &quantized)?;
                    (bytes, slot)
                }
            };

            kv.put(vid_key, new_id.to_le_bytes().to_vec())?;
            kv.put(
                scratch.vdoc_key(new_id).to_vec(),
                doc_id.as_bytes().to_vec(),
            )?;
            kv.put(scratch.vvec_key(new_id).to_vec(), encoded_vec)?;

            let Some(entry_point) = meta.entry_point else {
                for lc in 0..=node_level {
                    state.set_neighbors(new_slot, new_id, lc, Vec::new());
                }
                meta.entry_point = Some(new_id);
                meta.max_level = node_level;
                meta.count = 1;
                meta_dirty = true;
                continue;
            };

            // Phase 1: Greedy descent from top layer down to `node_level + 1`.
            let mut curr_ep = entry_point;
            if meta.max_level > node_level {
                curr_ep = self.greedy_descend_batch(
                    kv,
                    &mut scratch,
                    &mut neighbors_buf,
                    state,
                    meta.metric,
                    &qv,
                    curr_ep,
                    meta.max_level,
                    node_level + 1,
                )?;
            }

            // Phase 2: Beam search and heuristic bidirectional linking on layers `min(L, max_level)..=0`.
            let connect_top = node_level.min(meta.max_level);
            for lc in (0..=connect_top).rev() {
                self.search_layer_batch_into(
                    kv,
                    &mut scratch,
                    &mut neighbors_buf,
                    state,
                    &mut search_candidates,
                    &mut search_results,
                    meta.metric,
                    &qv,
                    curr_ep,
                    HNSW_EF_CONSTRUCTION,
                    lc,
                    &mut layer_candidates,
                )?;

                let m_max = max_links_for_level(lc);
                self.select_neighbors_heuristic_batch_into(
                    kv,
                    &mut scratch,
                    state,
                    &mut prune_scratch,
                    meta.metric,
                    &layer_candidates,
                    m_max,
                    &mut selected_neighbors,
                )?;

                state.set_neighbors_from_slice(new_slot, new_id, lc, &selected_neighbors);

                for &nb_id in &selected_neighbors {
                    let nb_slot = state.ensure_slot_loaded(kv, &mut scratch, nb_id)?;
                    if state.try_append_neighbor_in_place(nb_slot, nb_id, lc, new_id, m_max)
                        == Some(true)
                    {
                        continue;
                    }
                    state.read_neighbors_into(kv, &mut scratch, nb_id, lc, &mut neighbors_buf)?;
                    if !neighbors_buf.contains(&new_id) {
                        neighbors_buf.push(new_id);
                    }
                    if neighbors_buf.len() > m_max {
                        self.prune_neighbors_for_node_batch_into(
                            kv,
                            &mut scratch,
                            state,
                            &mut prune_scratch,
                            meta.metric,
                            nb_id,
                            nb_slot,
                            &neighbors_buf,
                            m_max,
                            &mut pruned_buf,
                        )?;
                        state.set_neighbors_from_slice(nb_slot, nb_id, lc, &pruned_buf);
                    } else {
                        state.set_neighbors_from_slice(nb_slot, nb_id, lc, &neighbors_buf);
                    }
                }

                if let Some(&(_, closest_id)) = layer_candidates.first() {
                    curr_ep = closest_id;
                }
            }

            // Phase 3: Promote `new_id` if its deterministic level exceeds the current graph height.
            if node_level > meta.max_level {
                for lc in (meta.max_level + 1)..=node_level {
                    state.set_neighbors(new_slot, new_id, lc, Vec::new());
                }
                meta.entry_point = Some(new_id);
                meta.max_level = node_level;
            }

            meta.count = meta
                .count
                .checked_add(1)
                .ok_or_else(|| IndexError::Codec("vector count overflow".to_string()))?;
            meta_dirty = true;
        }

        if let Some(ref mut state) = state_opt {
            state.flush_dirty(kv, &mut scratch)?;
        }
        if meta_dirty {
            if let Some(meta) = meta_opt {
                kv.put(self.vmeta_key(), meta.encode())?;
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn greedy_descend_batch<K: KvRead + ?Sized>(
        &self,
        kv: &K,
        scratch: &mut KeyScratch,
        neighbors_buf: &mut Vec<u64>,
        state: &mut BatchVectorState,
        metric: DistanceMetric,
        qv: &QueryVector<'_>,
        start_ep: u64,
        from_level: u8,
        to_level: u8,
    ) -> Result<u64, IndexError> {
        let mut curr_id = start_ep;
        let curr_slot = state.ensure_slot_loaded(kv, scratch, curr_id)? as usize;
        let mut curr_dist = if state.present[curr_slot] {
            state
                .slab
                .distance_to_query(metric, state.dim, qv, curr_slot)
        } else {
            f32::INFINITY
        };

        for lc in (to_level..=from_level).rev() {
            loop {
                state.read_neighbors_into(kv, scratch, curr_id, lc, neighbors_buf)?;
                let mut best_id = curr_id;
                let mut best_dist = curr_dist;
                for &nb_id in neighbors_buf.iter() {
                    let nb_slot = state.ensure_slot_loaded(kv, scratch, nb_id)? as usize;
                    if !state.present[nb_slot] {
                        continue;
                    }
                    let d = state.slab.distance_to_query(metric, state.dim, qv, nb_slot);
                    if d.total_cmp(&best_dist) == Ordering::Less
                        || (d.total_cmp(&best_dist) == Ordering::Equal && nb_id < best_id)
                    {
                        best_dist = d;
                        best_id = nb_id;
                    }
                }
                if best_id == curr_id {
                    break;
                }
                curr_id = best_id;
                curr_dist = best_dist;
            }
        }

        Ok(curr_id)
    }

    #[allow(clippy::too_many_arguments)]
    fn search_layer_batch_into<K: KvRead + ?Sized>(
        &self,
        kv: &K,
        scratch: &mut KeyScratch,
        neighbors_buf: &mut Vec<u64>,
        state: &mut BatchVectorState,
        candidates: &mut BinaryHeap<MinCand>,
        results: &mut BinaryHeap<MaxCand>,
        metric: DistanceMetric,
        qv: &QueryVector<'_>,
        entry_point: u64,
        ef: usize,
        level: u8,
        out: &mut Vec<(f32, u64)>,
    ) -> Result<(), IndexError> {
        candidates.clear();
        results.clear();
        out.clear();
        let stamp = state.next_visited_stamp();

        let ep_slot = state.ensure_slot_loaded(kv, scratch, entry_point)? as usize;
        if state.present[ep_slot] {
            let ep_dist = state.slab.distance_to_query(metric, state.dim, qv, ep_slot);
            state.visited_stamps[ep_slot] = stamp;
            candidates.push(MinCand {
                dist: ep_dist,
                id: entry_point,
            });
            results.push(MaxCand {
                dist: ep_dist,
                id: entry_point,
            });
        }

        while let Some(curr) = candidates.pop() {
            let farthest = results.peek().map(|r| r.dist).unwrap_or(f32::INFINITY);
            if curr.dist.total_cmp(&farthest) == Ordering::Greater && results.len() >= ef {
                break;
            }

            state.read_neighbors_into(kv, scratch, curr.id, level, neighbors_buf)?;
            for &nb_id in neighbors_buf.iter() {
                let nb_slot = state.ensure_slot_loaded(kv, scratch, nb_id)? as usize;
                if state.visited_stamps[nb_slot] == stamp {
                    continue;
                }
                state.visited_stamps[nb_slot] = stamp;
                if !state.present[nb_slot] {
                    continue;
                }
                let d = state.slab.distance_to_query(metric, state.dim, qv, nb_slot);
                let farthest = results.peek().map(|r| r.dist).unwrap_or(f32::INFINITY);
                if d.total_cmp(&farthest) == Ordering::Less || results.len() < ef {
                    candidates.push(MinCand { dist: d, id: nb_id });
                    results.push(MaxCand { dist: d, id: nb_id });
                    if results.len() > ef {
                        results.pop();
                    }
                }
            }
        }

        out.extend(results.drain().map(|c| (c.dist, c.id)));
        out.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn select_neighbors_heuristic_batch_into<K: KvRead + ?Sized>(
        &self,
        kv: &K,
        scratch: &mut KeyScratch,
        state: &mut BatchVectorState,
        prune: &mut BatchPruneScratch,
        metric: DistanceMetric,
        sorted_candidates: &[(f32, u64)],
        max_m: usize,
        out: &mut Vec<u64>,
    ) -> Result<(), IndexError> {
        out.clear();
        if sorted_candidates.is_empty() || max_m == 0 {
            return Ok(());
        }

        prune.scored.clear();
        for &(cand_dist, cand_id) in sorted_candidates {
            let cand_slot = state.ensure_slot_loaded(kv, scratch, cand_id)?;
            if state.present[cand_slot as usize] {
                prune.scored.push((cand_dist, cand_id, cand_slot));
            }
        }

        prune.selected.clear();
        prune.discarded.clear();
        run_diversity_heuristic_on_slab(&state.slab, metric, state.dim, max_m, prune);
        out.extend(prune.selected.iter().map(|&(_, id, _)| id));
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn prune_neighbors_for_node_batch_into<K: KvRead + ?Sized>(
        &self,
        kv: &K,
        scratch: &mut KeyScratch,
        state: &mut BatchVectorState,
        prune: &mut BatchPruneScratch,
        metric: DistanceMetric,
        owner_id: u64,
        owner_slot: u32,
        candidate_ids: &[u64],
        max_m: usize,
        out: &mut Vec<u64>,
    ) -> Result<(), IndexError> {
        out.clear();
        if !state.present[owner_slot as usize] {
            return Ok(());
        }

        let seen_stamp = state.next_seen_stamp();
        prune.scored.clear();
        let dim = state.dim;
        for &cid in candidate_ids {
            if cid == owner_id {
                continue;
            }
            let cslot = state.ensure_slot_loaded(kv, scratch, cid)?;
            let cidx = cslot as usize;
            if state.seen_stamps[cidx] == seen_stamp {
                continue;
            }
            state.seen_stamps[cidx] = seen_stamp;
            if state.present[cidx] {
                let d = state
                    .slab
                    .pair_distance(metric, dim, owner_slot as usize, cidx);
                prune.scored.push((d, cid, cslot));
            }
        }
        prune
            .scored
            .sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

        prune.selected.clear();
        prune.discarded.clear();
        run_diversity_heuristic_on_slab(&state.slab, metric, dim, max_m, prune);
        out.extend(prune.selected.iter().map(|&(_, id, _)| id));
        Ok(())
    }
}

/// Executes Malkov & Yashunin Algorithm 4 diversity heuristic with `BatchVecSlab` and
/// `DistanceMetric` dispatched ONCE outside the O(M^2) inner pair-distance loop.
fn run_diversity_heuristic_on_slab(
    slab: &BatchVecSlab,
    metric: DistanceMetric,
    dim: usize,
    max_m: usize,
    prune: &mut BatchPruneScratch,
) {
    match (slab, metric) {
        (BatchVecSlab::Fp32 { norms, data }, DistanceMetric::Cosine) => {
            for &(cand_dist, cand_id, cand_slot) in &prune.scored {
                if prune.selected.len() >= max_m {
                    break;
                }
                let ca = cand_slot as usize;
                let sa = ca * dim;
                let va = &data[sa..sa + dim];
                let na = norms[ca];
                let mut diverse = true;
                for &(_, _, sel_slot) in &prune.selected {
                    let cb = sel_slot as usize;
                    let sb = cb * dim;
                    if cosine_distance_lt_exact(va, na, &data[sb..sb + dim], norms[cb], cand_dist) {
                        diverse = false;
                        break;
                    }
                }
                if diverse {
                    prune.selected.push((cand_dist, cand_id, cand_slot));
                } else {
                    prune.discarded.push((cand_dist, cand_id, cand_slot));
                }
            }
        }
        (BatchVecSlab::Fp32 { data, .. }, DistanceMetric::DotProduct) => {
            for &(cand_dist, cand_id, cand_slot) in &prune.scored {
                if prune.selected.len() >= max_m {
                    break;
                }
                let sa = (cand_slot as usize) * dim;
                let va = &data[sa..sa + dim];
                let mut diverse = true;
                for &(_, _, sel_slot) in &prune.selected {
                    let sb = (sel_slot as usize) * dim;
                    if -dot_product(va, &data[sb..sb + dim]) < cand_dist {
                        diverse = false;
                        break;
                    }
                }
                if diverse {
                    prune.selected.push((cand_dist, cand_id, cand_slot));
                } else {
                    prune.discarded.push((cand_dist, cand_id, cand_slot));
                }
            }
        }
        (BatchVecSlab::Fp32 { data, .. }, DistanceMetric::L2) => {
            for &(cand_dist, cand_id, cand_slot) in &prune.scored {
                if prune.selected.len() >= max_m {
                    break;
                }
                let sa = (cand_slot as usize) * dim;
                let va = &data[sa..sa + dim];
                let mut diverse = true;
                for &(_, _, sel_slot) in &prune.selected {
                    let sb = (sel_slot as usize) * dim;
                    if l2_squared(va, &data[sb..sb + dim]) < cand_dist {
                        diverse = false;
                        break;
                    }
                }
                if diverse {
                    prune.selected.push((cand_dist, cand_id, cand_slot));
                } else {
                    prune.discarded.push((cand_dist, cand_id, cand_slot));
                }
            }
        }
        (
            BatchVecSlab::Sq8 {
                params,
                code_sums,
                codes,
            },
            metric,
        ) => {
            for &(cand_dist, cand_id, cand_slot) in &prune.scored {
                if prune.selected.len() >= max_m {
                    break;
                }
                let ca = cand_slot as usize;
                let sa = ca * dim;
                let va = &codes[sa..sa + dim];
                let pa = params[ca];
                let sum_a = code_sums[ca];
                let mut diverse = true;
                for &(_, _, sel_slot) in &prune.selected {
                    let cb = sel_slot as usize;
                    let sb = cb * dim;
                    if sq8_pair_distance(
                        metric,
                        pa,
                        sum_a,
                        va,
                        params[cb],
                        code_sums[cb],
                        &codes[sb..sb + dim],
                    ) < cand_dist
                    {
                        diverse = false;
                        break;
                    }
                }
                if diverse {
                    prune.selected.push((cand_dist, cand_id, cand_slot));
                } else {
                    prune.discarded.push((cand_dist, cand_id, cand_slot));
                }
            }
        }
        (BatchVecSlab::Mixed { .. }, metric) => {
            for &(cand_dist, cand_id, cand_slot) in &prune.scored {
                if prune.selected.len() >= max_m {
                    break;
                }
                let mut diverse = true;
                for &(_, _, sel_slot) in &prune.selected {
                    if slab.pair_distance(metric, dim, cand_slot as usize, sel_slot as usize)
                        < cand_dist
                    {
                        diverse = false;
                        break;
                    }
                }
                if diverse {
                    prune.selected.push((cand_dist, cand_id, cand_slot));
                } else {
                    prune.discarded.push((cand_dist, cand_id, cand_slot));
                }
            }
        }
    }

    for &(cand_dist, cand_id, cand_slot) in &prune.discarded {
        if prune.selected.len() >= max_m {
            break;
        }
        prune.selected.push((cand_dist, cand_id, cand_slot));
    }
}
