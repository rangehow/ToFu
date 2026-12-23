use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap, HashSet};

use crate::kv::KvRead;
use crate::IndexError;

use super::distance::{
    distance_from_raw_vvec, stored_distance, stored_pair_distance, to_vector_hit,
};
use super::index::VectorIndex;
use super::quantization::{decode_neighbors_into, decode_stored_vector, QueryVector, StoredVector};
use super::schema::{DistanceMetric, KeyScratch, VectorHit, HNSW_EF_SEARCH, HNSW_M, HNSW_M_MAX0};

fn decode_doc_id(internal_id: u64, bytes: &[u8]) -> Result<&str, IndexError> {
    std::str::from_utf8(bytes)
        .map_err(|e| IndexError::Codec(format!("non-UTF8 vdoc for id {internal_id}: {e}")))
}

fn missing_doc_id(internal_id: u64) -> IndexError {
    IndexError::Codec(format!(
        "missing vdoc entry for internal vector id {internal_id}"
    ))
}

/// One uncached search on one KV snapshot. Upper layers can compare the same
/// neighbor repeatedly. At layer zero each score is consumed once, so this
/// map also serves as the beam's visited set.
///
/// The requested beam can be arbitrarily wide and the graph size is only
/// known from a stored header. Start query buffers at the minimum search
/// beam and grow with actual visits, keeping the full beam for traversal.
pub(super) struct QueryDistances<'a> {
    query: QueryVector<'a>,
    metric: DistanceMetric,
    pending: HashMap<u64, Option<f32>>,
}

impl<'a> QueryDistances<'a> {
    pub(super) fn new(query: QueryVector<'a>, metric: DistanceMetric) -> Self {
        Self {
            query,
            metric,
            pending: HashMap::with_capacity(HNSW_EF_SEARCH * 4),
        }
    }

    fn read<K: KvRead + ?Sized>(
        &self,
        kv: &K,
        scratch: &mut KeyScratch,
        id: u64,
    ) -> Result<Option<f32>, IndexError> {
        let mut dist = None;
        kv.get_with(scratch.vvec_key(id), &mut |bytes| {
            dist = Some(distance_from_raw_vvec(
                bytes,
                self.query.values.len(),
                self.metric,
                &self.query,
            )?);
            Ok(())
        })?;
        Ok(dist)
    }

    fn upper_distance<K: KvRead + ?Sized>(
        &mut self,
        kv: &K,
        scratch: &mut KeyScratch,
        id: u64,
    ) -> Result<Option<f32>, IndexError> {
        if let Some(&dist) = self.pending.get(&id) {
            return Ok(dist);
        }
        let dist = self.read(kv, scratch, id)?;
        self.pending.insert(id, dist);
        Ok(dist)
    }

    fn visit_base<K: KvRead + ?Sized>(
        &mut self,
        kv: &K,
        scratch: &mut KeyScratch,
        id: u64,
    ) -> Result<Option<f32>, IndexError> {
        // A missing vector and an already visited node both have no score left.
        match self.pending.insert(id, None) {
            Some(dist) => Ok(dist),
            None => self.read(kv, scratch, id),
        }
    }
}

fn query_heaps() -> (BinaryHeap<MinCand>, BinaryHeap<MaxCand>) {
    (
        BinaryHeap::with_capacity(HNSW_EF_SEARCH * 2),
        BinaryHeap::with_capacity(HNSW_EF_SEARCH + 1),
    )
}

/// Reusable scratch buffers for HNSW beam search, avoiding per-layer heap churn.
pub(super) struct HnswSearchScratch {
    visited: HashSet<u64>,
    candidates: BinaryHeap<MinCand>,
    results: BinaryHeap<MaxCand>,
}

impl HnswSearchScratch {
    pub(super) fn with_ef(ef: usize) -> Self {
        Self {
            visited: HashSet::with_capacity(ef.saturating_mul(4)),
            candidates: BinaryHeap::with_capacity(ef.saturating_mul(2)),
            results: BinaryHeap::with_capacity(ef + 1),
        }
    }

    pub(super) fn clear(&mut self) {
        self.visited.clear();
        self.candidates.clear();
        self.results.clear();
    }
}

/// Reusable scratch buffers for HNSW heuristic pruning, avoiding per-neighbor allocations.
pub(super) struct HnswPruneScratch {
    scored: Vec<(f32, u64)>,
    seen: HashSet<u64>,
    selected: Vec<(f32, u64)>,
    discarded: Vec<(f32, u64)>,
}

impl HnswPruneScratch {
    pub(super) fn new() -> Self {
        Self {
            scored: Vec::with_capacity(HNSW_M_MAX0 + 1),
            seen: HashSet::with_capacity(HNSW_M_MAX0 + 1),
            selected: Vec::with_capacity(HNSW_M_MAX0),
            discarded: Vec::with_capacity(HNSW_M_MAX0),
        }
    }
}

impl VectorIndex {
    pub(super) fn exact_scan_unfiltered<K: KvRead + ?Sized>(
        &self,
        kv: &K,
        scratch: &mut KeyScratch,
        dim: usize,
        metric: DistanceMetric,
        qv: &QueryVector<'_>,
        limit: usize,
    ) -> Result<Vec<VectorHit>, IndexError> {
        let prefix = self.vvec_prefix();
        let mut scored: Vec<(f32, u64)> = Vec::new();

        kv.scan_prefix_each(&prefix, &mut |key, val| {
            if key.len() != prefix.len() + 8 {
                return Err(IndexError::Codec(
                    "malformed vvec key length during exact scan".to_string(),
                ));
            }
            let mut id_bytes = [0u8; 8];
            id_bytes.copy_from_slice(&key[prefix.len()..]);
            let internal_id = u64::from_be_bytes(id_bytes);

            let dist = distance_from_raw_vvec(val, dim, metric, qv)?;
            scored.push((dist, internal_id));
            Ok(())
        })?;

        if scored.is_empty() {
            return Ok(Vec::new());
        }

        scored.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

        // Resolve `vdoc` only for top-`limit` (plus any exact distance ties at the cutoff so
        // canonical `doc_id` tie-breaking stays 100% exact).
        let resolve_count = if scored.len() > limit {
            let cutoff_dist = scored[limit - 1].0;
            let mut n = limit;
            while n < scored.len() && scored[n].0.total_cmp(&cutoff_dist) == Ordering::Equal {
                n += 1;
            }
            n
        } else {
            scored.len()
        };

        let mut resolved: Vec<(f32, String)> = Vec::with_capacity(resolve_count);
        for &(dist, internal_id) in &scored[..resolve_count] {
            let doc_id = self.get_doc_id_scratch(kv, scratch, internal_id)?;
            resolved.push((dist, doc_id));
        }

        resolved.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        resolved.truncate(limit);

        Ok(resolved
            .into_iter()
            .map(|(internal_dist, doc_id)| to_vector_hit(doc_id, metric, internal_dist))
            .collect())
    }

    pub(super) fn exact_scan_filtered<K, F>(
        &self,
        kv: &K,
        scratch: &mut KeyScratch,
        dim: usize,
        metric: DistanceMetric,
        qv: &QueryVector<'_>,
        limit: usize,
        predicate: &mut F,
    ) -> Result<Vec<VectorHit>, IndexError>
    where
        K: KvRead + ?Sized,
        F: FnMut(&str) -> Result<bool, IndexError>,
    {
        let prefix = self.vvec_prefix();
        // Transaction-backed visitors hold the read borrow until the scan returns.
        // Keep only distances (including deferred codec errors), never vector bytes.
        let mut distances = Vec::new();

        kv.scan_prefix_each(&prefix, &mut |key, val| {
            if key.len() != prefix.len() + 8 {
                return Err(IndexError::Codec(
                    "malformed vvec key length during exact scan".to_string(),
                ));
            }
            let mut id_bytes = [0u8; 8];
            id_bytes.copy_from_slice(&key[prefix.len()..]);
            let internal_id = u64::from_be_bytes(id_bytes);

            distances.push((internal_id, distance_from_raw_vvec(val, dim, metric, qv)));
            Ok(())
        })?;

        if distances.is_empty() {
            return Ok(Vec::new());
        }

        // Both prefixes sort by big-endian internal ID. Match the exact key so
        // orphan rows cannot shift IDs, and a missing key stops the matched prefix.
        // Pack IDs together until the scan releases the transaction for predicates.
        let mut doc_bytes = Vec::new();
        let mut doc_ends = Vec::with_capacity(distances.len());
        kv.scan_prefix_each(&self.vdoc_prefix(), &mut |key, val| {
            if let Some(&(id, _)) = distances.get(doc_ends.len()) {
                if key == scratch.vdoc_key(id) {
                    doc_bytes.extend_from_slice(val);
                    doc_ends.push(doc_bytes.len());
                }
            }
            Ok(())
        })?;

        // Preserve per-vector validation order, including errors from the predicate.
        let mut scored = Vec::new();
        let mut start = 0;
        let mut ends = doc_ends.into_iter();
        for (internal_id, distance) in distances {
            let end = ends.next().ok_or_else(|| missing_doc_id(internal_id))?;
            let doc_id = decode_doc_id(internal_id, &doc_bytes[start..end])?;
            start = end;
            if predicate(doc_id)? {
                scored.push((distance?, doc_id));
            }
        }
        scored.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(b.1)));
        scored.truncate(limit);

        Ok(scored
            .into_iter()
            .map(|(internal_dist, doc_id)| to_vector_hit(doc_id.to_owned(), metric, internal_dist))
            .collect())
    }

    pub(super) fn greedy_descend_zerocopy<K: KvRead + ?Sized>(
        &self,
        kv: &K,
        scratch: &mut KeyScratch,
        neighbors_buf: &mut Vec<u64>,
        distances: &mut QueryDistances<'_>,
        start_ep: u64,
        from_level: u8,
    ) -> Result<u64, IndexError> {
        if from_level == 0 {
            return Ok(start_ep);
        }
        let mut curr_id = start_ep;
        let mut curr_dist = distances
            .upper_distance(kv, scratch, curr_id)?
            .unwrap_or(f32::INFINITY);

        for lc in (1..=from_level).rev() {
            loop {
                self.read_neighbors_into(kv, scratch, curr_id, lc, neighbors_buf)?;
                let mut best_id = curr_id;
                let mut best_dist = curr_dist;

                for &nb_id in neighbors_buf.iter() {
                    let Some(d) = distances.upper_distance(kv, scratch, nb_id)? else {
                        continue;
                    };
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

    pub(super) fn greedy_descend_cached<K: KvRead + ?Sized>(
        &self,
        kv: &K,
        scratch: &mut KeyScratch,
        neighbors_buf: &mut Vec<u64>,
        cache: &mut HashMap<u64, Option<StoredVector>>,
        dim: usize,
        metric: DistanceMetric,
        qv: &QueryVector<'_>,
        start_ep: u64,
        from_level: u8,
        to_level: u8,
    ) -> Result<u64, IndexError> {
        let mut curr_id = start_ep;
        let mut curr_dist = self
            .distance_to_node_cached(kv, scratch, cache, dim, metric, qv, curr_id)?
            .unwrap_or(f32::INFINITY);

        for lc in (to_level..=from_level).rev() {
            loop {
                self.read_neighbors_into(kv, scratch, curr_id, lc, neighbors_buf)?;
                let mut best_id = curr_id;
                let mut best_dist = curr_dist;
                for &nb_id in neighbors_buf.iter() {
                    let Some(d) =
                        self.distance_to_node_cached(kv, scratch, cache, dim, metric, qv, nb_id)?
                    else {
                        continue;
                    };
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

    pub(super) fn search_base_zerocopy<K: KvRead + ?Sized>(
        &self,
        kv: &K,
        scratch: &mut KeyScratch,
        neighbors_buf: &mut Vec<u64>,
        mut distances: QueryDistances<'_>,
        entry_point: u64,
        ef: usize,
    ) -> Result<Vec<(f32, u64)>, IndexError> {
        let (mut candidates, mut results) = query_heaps();

        if let Some(ep_dist) = distances.visit_base(kv, scratch, entry_point)? {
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

            self.read_neighbors_into(kv, scratch, curr.id, 0, neighbors_buf)?;
            for &nb_id in neighbors_buf.iter() {
                let Some(d) = distances.visit_base(kv, scratch, nb_id)? else {
                    continue;
                };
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

        let mut sorted: Vec<(f32, u64)> = results.into_iter().map(|c| (c.dist, c.id)).collect();
        sorted.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        Ok(sorted)
    }

    pub(super) fn search_layer_cached_into<K: KvRead + ?Sized>(
        &self,
        kv: &K,
        scratch: &mut KeyScratch,
        neighbors_buf: &mut Vec<u64>,
        cache: &mut HashMap<u64, Option<StoredVector>>,
        search: &mut HnswSearchScratch,
        dim: usize,
        metric: DistanceMetric,
        qv: &QueryVector<'_>,
        entry_point: u64,
        ef: usize,
        level: u8,
        out: &mut Vec<(f32, u64)>,
    ) -> Result<(), IndexError> {
        search.clear();
        out.clear();

        if let Some(ep_dist) =
            self.distance_to_node_cached(kv, scratch, cache, dim, metric, qv, entry_point)?
        {
            search.visited.insert(entry_point);
            search.candidates.push(MinCand {
                dist: ep_dist,
                id: entry_point,
            });
            search.results.push(MaxCand {
                dist: ep_dist,
                id: entry_point,
            });
        }

        while let Some(curr) = search.candidates.pop() {
            let farthest = search
                .results
                .peek()
                .map(|r| r.dist)
                .unwrap_or(f32::INFINITY);
            if curr.dist.total_cmp(&farthest) == Ordering::Greater && search.results.len() >= ef {
                break;
            }

            self.read_neighbors_into(kv, scratch, curr.id, level, neighbors_buf)?;
            for &nb_id in neighbors_buf.iter() {
                if !search.visited.insert(nb_id) {
                    continue;
                }
                let Some(d) =
                    self.distance_to_node_cached(kv, scratch, cache, dim, metric, qv, nb_id)?
                else {
                    continue;
                };
                let farthest = search
                    .results
                    .peek()
                    .map(|r| r.dist)
                    .unwrap_or(f32::INFINITY);
                if d.total_cmp(&farthest) == Ordering::Less || search.results.len() < ef {
                    search.candidates.push(MinCand { dist: d, id: nb_id });
                    search.results.push(MaxCand { dist: d, id: nb_id });
                    if search.results.len() > ef {
                        search.results.pop();
                    }
                }
            }
        }

        out.extend(search.results.drain().map(|c| (c.dist, c.id)));
        out.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        Ok(())
    }

    pub(super) fn search_base_filtered_zerocopy<K, F>(
        &self,
        kv: &K,
        scratch: &mut KeyScratch,
        neighbors_buf: &mut Vec<u64>,
        mut distances: QueryDistances<'_>,
        entry_point: u64,
        ef: usize,
        predicate: &mut F,
    ) -> Result<Vec<(f32, String)>, IndexError>
    where
        K: KvRead + ?Sized,
        F: FnMut(&str) -> Result<bool, IndexError>,
    {
        let (mut candidates, mut matched) = query_heaps();
        let mut doc_ids: HashMap<u64, String> = HashMap::with_capacity(HNSW_EF_SEARCH + 1);

        if let Some(ep_dist) = distances.visit_base(kv, scratch, entry_point)? {
            candidates.push(MinCand {
                dist: ep_dist,
                id: entry_point,
            });
            let ep_doc = self.get_doc_id_scratch(kv, scratch, entry_point)?;
            if predicate(&ep_doc)? {
                doc_ids.insert(entry_point, ep_doc);
                matched.push(MaxCand {
                    dist: ep_dist,
                    id: entry_point,
                });
            }
        }

        while let Some(curr) = candidates.pop() {
            let farthest = matched.peek().map(|r| r.dist).unwrap_or(f32::INFINITY);
            if curr.dist.total_cmp(&farthest) == Ordering::Greater && matched.len() >= ef {
                break;
            }

            self.read_neighbors_into(kv, scratch, curr.id, 0, neighbors_buf)?;
            for &nb_id in neighbors_buf.iter() {
                let Some(d) = distances.visit_base(kv, scratch, nb_id)? else {
                    continue;
                };
                let farthest = matched.peek().map(|r| r.dist).unwrap_or(f32::INFINITY);
                if d.total_cmp(&farthest) == Ordering::Less || matched.len() < ef {
                    candidates.push(MinCand { dist: d, id: nb_id });
                    let nb_doc = self.get_doc_id_scratch(kv, scratch, nb_id)?;
                    if predicate(&nb_doc)? {
                        doc_ids.insert(nb_id, nb_doc);
                        matched.push(MaxCand { dist: d, id: nb_id });
                        if matched.len() > ef {
                            if let Some(evicted) = matched.pop() {
                                doc_ids.remove(&evicted.id);
                            }
                        }
                    }
                }
            }
        }

        let mut out = Vec::with_capacity(matched.len());
        for cand in matched {
            if let Some(doc_id) = doc_ids.remove(&cand.id) {
                out.push((cand.dist, doc_id));
            }
        }
        Ok(out)
    }

    /// Malkov & Yashunin Algorithm 4 (`SELECT-NEIGHBORS-HEURISTIC`, `keepPrunedConnections = true`).
    pub(super) fn select_neighbors_heuristic_into<K: KvRead + ?Sized>(
        &self,
        kv: &K,
        scratch: &mut KeyScratch,
        cache: &mut HashMap<u64, Option<StoredVector>>,
        prune: &mut HnswPruneScratch,
        dim: usize,
        metric: DistanceMetric,
        sorted_candidates: &[(f32, u64)],
        max_m: usize,
        out: &mut Vec<u64>,
    ) -> Result<(), IndexError> {
        out.clear();
        if sorted_candidates.is_empty() || max_m == 0 {
            return Ok(());
        }

        for &(_, cand_id) in sorted_candidates {
            self.ensure_vector_loaded(kv, scratch, cache, dim, cand_id)?;
        }

        prune.selected.clear();
        prune.discarded.clear();

        for &(cand_dist, cand_id) in sorted_candidates {
            if prune.selected.len() >= max_m {
                break;
            }
            let Some(Some(cand_vec)) = cache.get(&cand_id) else {
                continue;
            };

            let mut diverse = true;
            for &(_, sel_id) in &prune.selected {
                if let Some(Some(sel_vec)) = cache.get(&sel_id) {
                    let inter_dist = stored_pair_distance(metric, cand_vec, sel_vec);
                    if inter_dist.total_cmp(&cand_dist) == Ordering::Less {
                        diverse = false;
                        break;
                    }
                }
            }

            if diverse {
                prune.selected.push((cand_dist, cand_id));
            } else {
                prune.discarded.push((cand_dist, cand_id));
            }
        }

        // `keepPrunedConnections = true`: fill remaining slots with closest discarded candidates.
        for &(cand_dist, cand_id) in &prune.discarded {
            if prune.selected.len() >= max_m {
                break;
            }
            prune.selected.push((cand_dist, cand_id));
        }

        out.extend(prune.selected.iter().map(|&(_, id)| id));
        Ok(())
    }

    pub(super) fn prune_neighbors_for_node_into<K: KvRead + ?Sized>(
        &self,
        kv: &K,
        scratch: &mut KeyScratch,
        cache: &mut HashMap<u64, Option<StoredVector>>,
        prune: &mut HnswPruneScratch,
        dim: usize,
        metric: DistanceMetric,
        owner_id: u64,
        candidate_ids: &[u64],
        max_m: usize,
        out: &mut Vec<u64>,
    ) -> Result<(), IndexError> {
        out.clear();
        if !self.ensure_vector_loaded(kv, scratch, cache, dim, owner_id)? {
            return Ok(());
        }
        for &cid in candidate_ids {
            if cid != owner_id {
                self.ensure_vector_loaded(kv, scratch, cache, dim, cid)?;
            }
        }

        let Some(Some(owner_vec)) = cache.get(&owner_id) else {
            return Ok(());
        };

        prune.scored.clear();
        prune.seen.clear();
        for &cid in candidate_ids {
            if cid == owner_id || !prune.seen.insert(cid) {
                continue;
            }
            if let Some(Some(cvec)) = cache.get(&cid) {
                let d = stored_pair_distance(metric, owner_vec, cvec);
                prune.scored.push((d, cid));
            }
        }
        prune
            .scored
            .sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

        // All candidate vectors are already loaded into `cache` above; run
        // heuristic selection directly from `prune.scored` without re-borrowing `prune`.
        prune.selected.clear();
        prune.discarded.clear();
        for &(cand_dist, cand_id) in &prune.scored {
            if prune.selected.len() >= max_m {
                break;
            }
            let Some(Some(cand_vec)) = cache.get(&cand_id) else {
                continue;
            };
            let mut diverse = true;
            for &(_, sel_id) in &prune.selected {
                if let Some(Some(sel_vec)) = cache.get(&sel_id) {
                    if stored_pair_distance(metric, cand_vec, sel_vec).total_cmp(&cand_dist)
                        == Ordering::Less
                    {
                        diverse = false;
                        break;
                    }
                }
            }
            if diverse {
                prune.selected.push((cand_dist, cand_id));
            } else {
                prune.discarded.push((cand_dist, cand_id));
            }
        }
        for &(cand_dist, cand_id) in &prune.discarded {
            if prune.selected.len() >= max_m {
                break;
            }
            prune.selected.push((cand_dist, cand_id));
        }
        out.extend(prune.selected.iter().map(|&(_, id)| id));
        Ok(())
    }

    pub(super) fn find_highest_level_node<K: KvRead + ?Sized>(
        &self,
        kv: &K,
    ) -> Result<(Option<u64>, u8), IndexError> {
        let prefix = self.vdoc_prefix();
        let mut best: Option<(u8, u64)> = None;

        kv.scan_prefix_each(&prefix, &mut |key, val| {
            if key.len() != prefix.len() + 8 {
                return Err(IndexError::Codec(
                    "malformed vdoc key length during entry point scan".to_string(),
                ));
            }
            let mut id_bytes = [0u8; 8];
            id_bytes.copy_from_slice(&key[prefix.len()..]);
            let id = u64::from_be_bytes(id_bytes);
            let doc_id = std::str::from_utf8(val)
                .map_err(|e| IndexError::Codec(format!("non-UTF8 vdoc value: {e}")))?;
            let level = Self::level_for_doc_id(doc_id);
            match best {
                None => best = Some((level, id)),
                Some((best_level, best_id))
                    if level > best_level || (level == best_level && id < best_id) =>
                {
                    best = Some((level, id));
                }
                _ => {}
            }
            Ok(())
        })?;

        Ok(match best {
            Some((level, id)) => (Some(id), level),
            None => (None, 0),
        })
    }

    pub(super) fn get_doc_id_scratch<K: KvRead + ?Sized>(
        &self,
        kv: &K,
        scratch: &mut KeyScratch,
        internal_id: u64,
    ) -> Result<String, IndexError> {
        let mut out = None;
        kv.get_with(scratch.vdoc_key(internal_id), &mut |bytes| {
            out = Some(decode_doc_id(internal_id, bytes)?.to_owned());
            Ok(())
        })?;
        out.ok_or_else(|| missing_doc_id(internal_id))
    }

    #[cfg(test)]
    pub(super) fn get_doc_id<K: KvRead + ?Sized>(
        &self,
        kv: &K,
        internal_id: u64,
    ) -> Result<String, IndexError> {
        let mut scratch = KeyScratch::new(&self.scope);
        self.get_doc_id_scratch(kv, &mut scratch, internal_id)
    }

    pub(super) fn read_neighbors_into<K: KvRead + ?Sized>(
        &self,
        kv: &K,
        scratch: &mut KeyScratch,
        internal_id: u64,
        level: u8,
        out: &mut Vec<u64>,
    ) -> Result<(), IndexError> {
        out.clear();
        kv.get_with(scratch.vnode_key(internal_id, level), &mut |bytes| {
            decode_neighbors_into(bytes, out)
        })?;
        Ok(())
    }

    pub(super) fn ensure_vector_loaded<K: KvRead + ?Sized>(
        &self,
        kv: &K,
        scratch: &mut KeyScratch,
        cache: &mut HashMap<u64, Option<StoredVector>>,
        dim: usize,
        internal_id: u64,
    ) -> Result<bool, IndexError> {
        if let Some(entry) = cache.get(&internal_id) {
            return Ok(entry.is_some());
        }
        let mut decoded = None;
        kv.get_with(scratch.vvec_key(internal_id), &mut |bytes| {
            decoded = Some(decode_stored_vector(bytes, dim)?);
            Ok(())
        })?;
        let present = decoded.is_some();
        cache.insert(internal_id, decoded);
        Ok(present)
    }

    pub(super) fn distance_to_node_cached<K: KvRead + ?Sized>(
        &self,
        kv: &K,
        scratch: &mut KeyScratch,
        cache: &mut HashMap<u64, Option<StoredVector>>,
        dim: usize,
        metric: DistanceMetric,
        qv: &QueryVector<'_>,
        internal_id: u64,
    ) -> Result<Option<f32>, IndexError> {
        if !self.ensure_vector_loaded(kv, scratch, cache, dim, internal_id)? {
            return Ok(None);
        }
        let Some(Some(stored)) = cache.get(&internal_id) else {
            return Ok(None);
        };
        Ok(Some(stored_distance(metric, qv, stored)))
    }
}

#[inline]
pub(super) fn max_links_for_level(level: u8) -> usize {
    if level == 0 {
        HNSW_M_MAX0
    } else {
        HNSW_M
    }
}

/// Min-heap candidate (pops smallest `(dist, id)` first).
#[derive(Debug, Clone, Copy)]
pub(super) struct MinCand {
    pub(super) dist: f32,
    pub(super) id: u64,
}

impl PartialEq for MinCand {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id && self.dist.total_cmp(&other.dist) == Ordering::Equal
    }
}

impl Eq for MinCand {}

impl PartialOrd for MinCand {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for MinCand {
    fn cmp(&self, other: &Self) -> Ordering {
        // Reversed ordering so BinaryHeap behaves as a min-heap.
        other
            .dist
            .total_cmp(&self.dist)
            .then_with(|| other.id.cmp(&self.id))
    }
}

/// Max-heap candidate (pops largest `(dist, id)` first).
#[derive(Debug, Clone, Copy)]
pub(super) struct MaxCand {
    pub(super) dist: f32,
    pub(super) id: u64,
}

impl PartialEq for MaxCand {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id && self.dist.total_cmp(&other.dist) == Ordering::Equal
    }
}

impl Eq for MaxCand {}

impl PartialOrd for MaxCand {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for MaxCand {
    fn cmp(&self, other: &Self) -> Ordering {
        self.dist
            .total_cmp(&other.dist)
            .then_with(|| self.id.cmp(&other.id))
    }
}
