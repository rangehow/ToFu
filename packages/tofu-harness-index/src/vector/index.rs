use std::collections::HashMap;

use crate::cache::HybridReadCache;
use crate::kv::{KvRead, KvWrite};
use crate::{validate_doc_id, IndexError, IndexScope};

use super::distance::{to_vector_hit, validate_vector};
use super::hnsw::{max_links_for_level, HnswPruneScratch, HnswSearchScratch, QueryDistances};
use super::quantization::{
    decode_neighbors_into, decode_u64_le, encode_fp32_vector, encode_neighbors, QuantizedVector,
    QueryVector, StoredVector,
};
use super::schema::{
    effective_ef_search, DistanceMetric, KeyScratch, VectorHit, VectorIndexConfig, VectorIndexMeta,
    VectorQuantization, EXACT_SCAN_THRESHOLD, HNSW_EF_CONSTRUCTION, HNSW_M, HNSW_M_MAX0,
};

/// Stateless handle to a KV-backed HNSW vector index scoped to an [`IndexScope`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VectorIndex {
    pub(super) scope: IndexScope,
    pub(super) metric: DistanceMetric,
    pub(super) quantization: VectorQuantization,
}

impl VectorIndex {
    /// Creates a full-precision (`Fp32`) vector index handle under `scope` using `metric`.
    pub fn new(scope: IndexScope, metric: DistanceMetric) -> Self {
        Self {
            scope,
            metric,
            quantization: VectorQuantization::Fp32,
        }
    }

    /// Creates a cosine-similarity `Fp32` vector index handle under `scope`.
    pub fn cosine(scope: IndexScope) -> Self {
        Self::new(scope, DistanceMetric::Cosine)
    }

    /// Creates a vector index handle configured with an explicit [`VectorIndexConfig`].
    pub fn with_config(scope: IndexScope, config: VectorIndexConfig) -> Self {
        Self {
            scope,
            metric: config.metric,
            quantization: config.quantization,
        }
    }

    /// Creates a vector index handle with explicit `metric` and `quantization`.
    pub fn with_quantization(
        scope: IndexScope,
        metric: DistanceMetric,
        quantization: VectorQuantization,
    ) -> Self {
        Self {
            scope,
            metric,
            quantization,
        }
    }

    /// Creates a cosine-similarity `SQ8`-quantized vector index handle under `scope`.
    pub fn cosine_sq8(scope: IndexScope) -> Self {
        Self::with_quantization(scope, DistanceMetric::Cosine, VectorQuantization::Sq8)
    }

    /// Returns the index's key-prefix scope.
    #[inline]
    pub fn scope(&self) -> &IndexScope {
        &self.scope
    }

    /// Returns the configured distance metric.
    #[inline]
    pub fn metric(&self) -> DistanceMetric {
        self.metric
    }

    /// Returns the configured write-path vector quantization mode.
    #[inline]
    pub fn quantization(&self) -> VectorQuantization {
        self.quantization
    }

    /// Returns the full [`VectorIndexConfig`].
    #[inline]
    pub fn config(&self) -> VectorIndexConfig {
        VectorIndexConfig {
            metric: self.metric,
            quantization: self.quantization,
        }
    }

    /// Computes the deterministic HNSW layer for `doc_id` from `BLAKE3(doc_id)`.
    pub fn level_for_doc_id(doc_id: &str) -> u8 {
        let hash = blake3::hash(doc_id.as_bytes());
        let mut raw_bytes = [0u8; 8];
        raw_bytes.copy_from_slice(&hash.as_bytes()[..8]);
        let raw = u64::from_le_bytes(raw_bytes);
        // Strictly positive uniform sample in (0.0, 1.0] using 53 mantissa bits.
        let u = ((raw >> 11) + 1) as f64 / ((1u64 << 53) as f64);
        let ml = 1.0_f64 / (HNSW_M as f64).ln();
        (-u.ln() * ml).floor().clamp(0.0, 31.0) as u8
    }

    #[inline]
    pub(crate) fn vmeta_key(&self) -> Vec<u8> {
        self.scope.join_key(b"vmeta")
    }

    #[inline]
    pub(super) fn vid_key(&self, doc_id: &str) -> Vec<u8> {
        self.scope.join_key2(b"vid/", doc_id.as_bytes())
    }

    #[inline]
    pub(crate) fn vdoc_prefix(&self) -> Vec<u8> {
        self.scope.join_key(b"vdoc/")
    }

    #[inline]
    pub(crate) fn vvec_prefix(&self) -> Vec<u8> {
        self.scope.join_key(b"vvec/")
    }

    #[inline]
    pub(crate) fn vnode_prefix(&self) -> Vec<u8> {
        self.scope.join_key(b"vnode/")
    }

    #[inline]
    fn vnode_node_prefix(&self, internal_id: u64) -> Vec<u8> {
        let prefix = self.scope.as_bytes();
        let mut out = Vec::with_capacity(prefix.len() + 1 + 6 + 8 + 1);
        out.extend_from_slice(prefix);
        out.push(b'/');
        out.extend_from_slice(b"vnode/");
        out.extend_from_slice(&internal_id.to_be_bytes());
        out.push(b'/');
        out
    }

    /// Reads the persisted [`VectorIndexMeta`], or `None` if no vectors are indexed.
    pub fn metadata<K: KvRead + ?Sized>(
        &self,
        kv: &K,
    ) -> Result<Option<VectorIndexMeta>, IndexError> {
        let mut out = None;
        kv.get_with(&self.vmeta_key(), &mut |bytes| {
            out = Some(VectorIndexMeta::decode(bytes)?);
            Ok(())
        })?;
        Ok(out)
    }

    /// Inserts or replaces the embedding for `doc_id`, maintaining the full HNSW graph.
    pub fn upsert_vector<K: KvWrite + ?Sized>(
        &self,
        kv: &mut K,
        doc_id: &str,
        vector: &[f32],
    ) -> Result<(), IndexError> {
        validate_doc_id(doc_id)?;
        validate_vector(vector)?;

        let dim = u32::try_from(vector.len())
            .map_err(|_| IndexError::InvalidVector("vector length exceeds u32::MAX".to_string()))?;

        // Validate against existing index metadata before mutating any keys.
        let initial_meta = self.metadata(kv)?;
        if let Some(existing_meta) = initial_meta {
            if existing_meta.dim != dim {
                return Err(IndexError::DimensionMismatch {
                    expected: existing_meta.dim as usize,
                    actual: vector.len(),
                });
            }
            if existing_meta.metric != self.metric {
                return Err(IndexError::MetricMismatch {
                    expected: existing_meta.metric,
                    actual: self.metric,
                });
            }
        }

        self.upsert_vector_validated(kv, doc_id, vector, initial_meta)
    }

    /// Inserts or replaces a pre-validated embedding using pre-loaded `initial_meta`.
    ///
    /// Callers MUST have validated `doc_id`, `vector`, and `initial_meta` dimension/metric
    /// compatibility before calling this method.
    pub(crate) fn upsert_vector_validated<K: KvWrite + ?Sized>(
        &self,
        kv: &mut K,
        doc_id: &str,
        vector: &[f32],
        initial_meta: Option<VectorIndexMeta>,
    ) -> Result<(), IndexError> {
        let dim = u32::try_from(vector.len())
            .map_err(|_| IndexError::InvalidVector("vector length exceeds u32::MAX".to_string()))?;

        // If `doc_id` already exists, cleanly remove the old graph node before re-linking.
        let vid_key = self.vid_key(doc_id);
        let mut meta = if kv.get_with(&vid_key, &mut |_| Ok(()))? {
            let prev_next = initial_meta.map(|m| m.next_internal_id);
            self.delete_vector(kv, doc_id)?;
            match self.metadata(kv)? {
                Some(m) => m,
                None => VectorIndexMeta {
                    dim,
                    metric: self.metric,
                    entry_point: None,
                    max_level: 0,
                    next_internal_id: prev_next.unwrap_or(1),
                    count: 0,
                    quantization: self.quantization,
                },
            }
        } else {
            match initial_meta {
                Some(m) => m,
                None => VectorIndexMeta {
                    dim,
                    metric: self.metric,
                    entry_point: None,
                    max_level: 0,
                    next_internal_id: 1,
                    count: 0,
                    quantization: self.quantization,
                },
            }
        };
        meta.quantization = self.quantization;

        let new_id = meta.next_internal_id;
        meta.next_internal_id = meta
            .next_internal_id
            .checked_add(1)
            .ok_or_else(|| IndexError::Codec("vector internal ID counter overflow".to_string()))?;

        let node_level = Self::level_for_doc_id(doc_id);
        let qv = QueryVector::new(vector);
        let (encoded_vec, new_stored) = match self.quantization {
            VectorQuantization::Fp32 => (
                encode_fp32_vector(qv.norm, vector),
                StoredVector::Fp32 {
                    norm: qv.norm,
                    values: vector.to_vec(),
                },
            ),
            VectorQuantization::Sq8 => {
                let quantized = QuantizedVector::from_validated(vector, qv.norm);
                let bytes = quantized.to_bytes();
                (bytes, StoredVector::from_quantized(quantized))
            }
        };

        let mut scratch = KeyScratch::new(&self.scope);
        kv.put(vid_key, new_id.to_le_bytes().to_vec())?;
        kv.put(
            scratch.vdoc_key(new_id).to_vec(),
            doc_id.as_bytes().to_vec(),
        )?;
        kv.put(scratch.vvec_key(new_id).to_vec(), encoded_vec)?;

        let Some(entry_point) = meta.entry_point else {
            for lc in 0..=node_level {
                kv.put(scratch.vnode_key(new_id, lc).to_vec(), Vec::new())?;
            }
            meta.entry_point = Some(new_id);
            meta.max_level = node_level;
            meta.count = 1;
            kv.put(self.vmeta_key(), meta.encode())?;
            return Ok(());
        };

        let dim_usize = meta.dim as usize;
        let mut neighbors_buf: Vec<u64> = Vec::with_capacity(HNSW_M_MAX0 + 1);
        let mut selected_neighbors: Vec<u64> = Vec::with_capacity(HNSW_M_MAX0);
        let mut pruned_buf: Vec<u64> = Vec::with_capacity(HNSW_M_MAX0);
        let mut layer_candidates: Vec<(f32, u64)> = Vec::with_capacity(HNSW_EF_CONSTRUCTION);
        let mut search_scratch = HnswSearchScratch::with_ef(HNSW_EF_CONSTRUCTION);
        let mut prune_scratch = HnswPruneScratch::new();
        let mut cache: HashMap<u64, Option<StoredVector>> = HashMap::new();
        cache.insert(new_id, Some(new_stored));

        // Phase 1: Greedy descent from top layer down to `node_level + 1`.
        let mut curr_ep = entry_point;
        if meta.max_level > node_level {
            curr_ep = self.greedy_descend_cached(
                kv,
                &mut scratch,
                &mut neighbors_buf,
                &mut cache,
                dim_usize,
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
            self.search_layer_cached_into(
                kv,
                &mut scratch,
                &mut neighbors_buf,
                &mut cache,
                &mut search_scratch,
                dim_usize,
                meta.metric,
                &qv,
                curr_ep,
                HNSW_EF_CONSTRUCTION,
                lc,
                &mut layer_candidates,
            )?;

            let m_max = max_links_for_level(lc);
            self.select_neighbors_heuristic_into(
                kv,
                &mut scratch,
                &mut cache,
                &mut prune_scratch,
                dim_usize,
                meta.metric,
                &layer_candidates,
                m_max,
                &mut selected_neighbors,
            )?;

            kv.put(
                scratch.vnode_key(new_id, lc).to_vec(),
                encode_neighbors(&selected_neighbors),
            )?;

            for &nb_id in &selected_neighbors {
                self.read_neighbors_into(kv, &mut scratch, nb_id, lc, &mut neighbors_buf)?;
                if !neighbors_buf.contains(&new_id) {
                    neighbors_buf.push(new_id);
                }
                let updated_links: &[u64] = if neighbors_buf.len() > m_max {
                    self.prune_neighbors_for_node_into(
                        kv,
                        &mut scratch,
                        &mut cache,
                        &mut prune_scratch,
                        dim_usize,
                        meta.metric,
                        nb_id,
                        &neighbors_buf,
                        m_max,
                        &mut pruned_buf,
                    )?;
                    &pruned_buf
                } else {
                    &neighbors_buf
                };
                kv.put(
                    scratch.vnode_key(nb_id, lc).to_vec(),
                    encode_neighbors(updated_links),
                )?;
            }

            if let Some(&(_, closest_id)) = layer_candidates.first() {
                curr_ep = closest_id;
            }
        }

        // Phase 3: Promote `new_id` if its deterministic level exceeds the current graph height.
        if node_level > meta.max_level {
            for lc in (meta.max_level + 1)..=node_level {
                kv.put(scratch.vnode_key(new_id, lc).to_vec(), Vec::new())?;
            }
            meta.entry_point = Some(new_id);
            meta.max_level = node_level;
        }

        meta.count = meta
            .count
            .checked_add(1)
            .ok_or_else(|| IndexError::Codec("vector count overflow".to_string()))?;
        kv.put(self.vmeta_key(), meta.encode())?;
        Ok(())
    }

    /// Removes `doc_id`'s vector from the index, repairing local HNSW links and updating
    /// `entry_point` / `max_level` if the deleted node was the graph entry point.
    ///
    /// Returns `Ok(true)` if the vector existed and was deleted, or `Ok(false)` if absent.
    pub fn delete_vector<K: KvWrite + ?Sized>(
        &self,
        kv: &mut K,
        doc_id: &str,
    ) -> Result<bool, IndexError> {
        validate_doc_id(doc_id)?;

        let Some(id_bytes) = kv.get(&self.vid_key(doc_id))? else {
            return Ok(false);
        };
        let del_id = decode_u64_le(&id_bytes, "vid")?;

        let Some(mut meta) = self.metadata(kv)? else {
            return Err(IndexError::Codec(format!(
                "vid exists for '{doc_id}' but vmeta is missing"
            )));
        };

        // Read every layer belonging to `del_id` via streaming scan.
        let node_prefix = self.vnode_node_prefix(del_id);
        let mut deleted_layers: Vec<(u8, Vec<u64>)> = Vec::new();
        kv.scan_prefix_each(&node_prefix, &mut |key, val| {
            if key.len() != node_prefix.len() + 1 {
                return Err(IndexError::Codec(
                    "malformed vnode key length during delete".to_string(),
                ));
            }
            let lc = key[node_prefix.len()];
            let mut neighbors = Vec::new();
            decode_neighbors_into(val, &mut neighbors)?;
            deleted_layers.push((lc, neighbors));
            Ok(())
        })?;

        let mut scratch = KeyScratch::new(&self.scope);

        // Delete the node's own keys first so subsequent live checks recognize `del_id` as gone.
        for &(lc, _) in &deleted_layers {
            kv.delete(scratch.vnode_key(del_id, lc))?;
        }
        kv.delete(&self.vid_key(doc_id))?;
        kv.delete(scratch.vdoc_key(del_id))?;
        kv.delete(scratch.vvec_key(del_id))?;

        meta.count = meta.count.saturating_sub(1);
        if meta.count == 0 {
            kv.delete(&self.vmeta_key())?;
            return Ok(true);
        }

        // Collect all surviving nodes across every layer that still hold an incoming
        // (possibly asymmetric) link to `del_id` so deleted IDs never poison neighbor slots.
        let vnode_prefix = self.vnode_prefix();
        let del_id_le = del_id.to_le_bytes();
        let mut incoming_by_layer: HashMap<u8, Vec<u64>> = HashMap::new();
        kv.scan_prefix_each(&vnode_prefix, &mut |key, val| {
            if key.len() != vnode_prefix.len() + 10 || key[vnode_prefix.len() + 8] != b'/' {
                return Err(IndexError::Codec(
                    "malformed vnode key length during delete".to_string(),
                ));
            }
            if val.len() % 8 != 0 {
                return Err(IndexError::Codec(format!(
                    "neighbor list byte length {} is not a multiple of 8",
                    val.len()
                )));
            }
            if val.chunks_exact(8).any(|chunk| chunk == del_id_le) {
                let mut id_bytes = [0u8; 8];
                id_bytes.copy_from_slice(&key[vnode_prefix.len()..vnode_prefix.len() + 8]);
                let nb_id = u64::from_be_bytes(id_bytes);
                let lc = key[vnode_prefix.len() + 9];
                if nb_id != del_id {
                    incoming_by_layer.entry(lc).or_default().push(nb_id);
                }
            }
            Ok(())
        })?;

        let dim_usize = meta.dim as usize;
        let mut nb_buf: Vec<u64> = Vec::with_capacity(HNSW_M_MAX0 + 1);
        let mut pruned_buf: Vec<u64> = Vec::with_capacity(HNSW_M_MAX0);
        let mut prune_scratch = HnswPruneScratch::new();
        let mut cache: HashMap<u64, Option<StoredVector>> = HashMap::new();
        let mut top_layer_live_peer: Option<u64> = None;

        // Clean all symmetric and asymmetric back-links and perform 1-hop neighborhood repair.
        let mut layer_entries: Vec<(u8, Vec<u64>)> = deleted_layers;
        for &lc in incoming_by_layer.keys() {
            if !layer_entries.iter().any(|(existing, _)| *existing == lc) {
                layer_entries.push((lc, Vec::new()));
            }
        }
        layer_entries.sort_by_key(|(lc, _)| *lc);

        for (lc, del_neighbors) in layer_entries {
            let mut live_peers = Vec::new();
            for nb_id in del_neighbors {
                if nb_id == del_id {
                    continue;
                }
                if self.ensure_vector_loaded(kv, &mut scratch, &mut cache, dim_usize, nb_id)?
                    && !live_peers.contains(&nb_id)
                {
                    live_peers.push(nb_id);
                }
            }
            if lc == meta.max_level && top_layer_live_peer.is_none() {
                top_layer_live_peer = live_peers.first().copied();
            }

            let mut affected_nodes = live_peers.clone();
            if let Some(incoming) = incoming_by_layer.remove(&lc) {
                for nb_id in incoming {
                    if !affected_nodes.contains(&nb_id)
                        && self.ensure_vector_loaded(
                            kv,
                            &mut scratch,
                            &mut cache,
                            dim_usize,
                            nb_id,
                        )?
                    {
                        affected_nodes.push(nb_id);
                    }
                }
            }
            if lc == meta.max_level && top_layer_live_peer.is_none() {
                top_layer_live_peer = affected_nodes.first().copied();
            }

            let m_max = max_links_for_level(lc);
            for nb_id in affected_nodes {
                self.read_neighbors_into(kv, &mut scratch, nb_id, lc, &mut nb_buf)?;
                // Strip `del_id` and any stale dead neighbor IDs before counting against `m_max`.
                let mut live_nb = Vec::with_capacity(nb_buf.len());
                for &id in &nb_buf {
                    if id != del_id
                        && !live_nb.contains(&id)
                        && self.ensure_vector_loaded(kv, &mut scratch, &mut cache, dim_usize, id)?
                    {
                        live_nb.push(id);
                    }
                }
                nb_buf = live_nb;

                // Reconnect `nb_id` to surviving 1-hop peers so deleting a bridge node never
                // fragments the graph.
                let updated: &[u64] = if nb_buf.len() < m_max && !live_peers.is_empty() {
                    for &peer_id in &live_peers {
                        if peer_id != nb_id && !nb_buf.contains(&peer_id) {
                            nb_buf.push(peer_id);
                        }
                    }
                    if nb_buf.len() > m_max {
                        self.prune_neighbors_for_node_into(
                            kv,
                            &mut scratch,
                            &mut cache,
                            &mut prune_scratch,
                            dim_usize,
                            meta.metric,
                            nb_id,
                            &nb_buf,
                            m_max,
                            &mut pruned_buf,
                        )?;
                        &pruned_buf
                    } else {
                        &nb_buf
                    }
                } else {
                    &nb_buf
                };

                kv.put(
                    scratch.vnode_key(nb_id, lc).to_vec(),
                    encode_neighbors(updated),
                )?;
            }
        }

        // Replace entry point if the deleted node was the entry point.
        if meta.entry_point == Some(del_id) {
            if let Some(peer) = top_layer_live_peer {
                meta.entry_point = Some(peer);
            } else {
                let (best_ep, best_level) = self.find_highest_level_node(kv)?;
                meta.entry_point = best_ep;
                meta.max_level = best_level;
            }
        }

        kv.put(self.vmeta_key(), meta.encode())?;
        Ok(true)
    }

    /// Searches for the `limit` nearest vectors to `query`.
    ///
    /// Automatically uses an exact linear scan when `count <= 256` and multi-layer HNSW
    /// traversal above `256`. Uses zero-copy raw byte distance evaluation and reusable key
    /// scratch buffers, resolving document IDs only for the final top-`limit` hits.
    pub fn search_vectors<K: KvRead + ?Sized>(
        &self,
        kv: &K,
        query: &[f32],
        limit: usize,
    ) -> Result<Vec<VectorHit>, IndexError> {
        validate_vector(query)?;
        if limit == 0 {
            return Ok(Vec::new());
        }

        let Some(meta) = self.metadata(kv)? else {
            return Ok(Vec::new());
        };
        if meta.count == 0 {
            return Ok(Vec::new());
        }
        meta.validate_query(self.metric, query)?;

        let qv = QueryVector::new(query);
        let dim_usize = meta.dim as usize;
        let mut scratch = KeyScratch::new(&self.scope);

        if meta.count <= EXACT_SCAN_THRESHOLD {
            return self.exact_scan_unfiltered(
                kv,
                &mut scratch,
                dim_usize,
                meta.metric,
                &qv,
                limit,
            );
        }

        let Some(entry_point) = meta.entry_point else {
            return Ok(Vec::new());
        };

        let mut neighbors_buf: Vec<u64> = Vec::with_capacity(HNSW_M_MAX0 + 1);
        let ef = effective_ef_search(meta.count, limit);
        let mut distances = QueryDistances::new(qv, meta.metric);
        let curr_ep = self.greedy_descend_zerocopy(
            kv,
            &mut scratch,
            &mut neighbors_buf,
            &mut distances,
            entry_point,
            meta.max_level,
        )?;
        let raw_hits = self.search_base_zerocopy(
            kv,
            &mut scratch,
            &mut neighbors_buf,
            distances,
            curr_ep,
            ef,
        )?;

        let resolve_count = if raw_hits.len() > limit {
            let cutoff_dist = raw_hits[limit - 1].0;
            let mut n = limit;
            while n < raw_hits.len()
                && raw_hits[n].0.total_cmp(&cutoff_dist) == std::cmp::Ordering::Equal
            {
                n += 1;
            }
            n
        } else {
            raw_hits.len()
        };

        let mut hits: Vec<(f32, String)> = Vec::with_capacity(resolve_count);
        for (dist, internal_id) in raw_hits.into_iter().take(resolve_count) {
            let doc_id = self.get_doc_id_scratch(kv, &mut scratch, internal_id)?;
            hits.push((dist, doc_id));
        }
        hits.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        hits.truncate(limit);

        Ok(hits
            .into_iter()
            .map(|(internal_dist, doc_id)| to_vector_hit(doc_id, meta.metric, internal_dist))
            .collect())
    }

    /// Searches for the `limit` nearest vectors to `query` accelerated by a COW-root-keyed [`HybridReadCache`].
    ///
    /// Produces 100% bit-for-bit identical results to [`Self::search_vectors`], while serving warm
    /// snapshots directly out of contiguous in-memory vector slabs and CSR HNSW adjacency lists
    /// with zero KV deserialization.
    pub fn search_vectors_cached<K: KvRead + ?Sized>(
        &self,
        kv: &K,
        cache: &HybridReadCache,
        root_fingerprint: [u8; 32],
        query: &[f32],
        limit: usize,
    ) -> Result<Vec<VectorHit>, IndexError> {
        cache.search_vectors(self, kv, root_fingerprint, query, limit)
    }

    /// Searches for the `limit` nearest vectors to `query` whose `doc_id` satisfies `predicate`.
    ///
    /// During HNSW traversal, non-matching nodes are still traversed to preserve graph
    /// navigability while only matching nodes count toward the dynamic candidate beam `ef`.
    pub fn search_vectors_filtered<K, F>(
        &self,
        kv: &K,
        query: &[f32],
        limit: usize,
        mut predicate: F,
    ) -> Result<Vec<VectorHit>, IndexError>
    where
        K: KvRead + ?Sized,
        F: FnMut(&str) -> Result<bool, IndexError>,
    {
        validate_vector(query)?;
        if limit == 0 {
            return Ok(Vec::new());
        }

        let Some(meta) = self.metadata(kv)? else {
            return Ok(Vec::new());
        };
        if meta.count == 0 {
            return Ok(Vec::new());
        }
        meta.validate_query(self.metric, query)?;

        let qv = QueryVector::new(query);
        let dim_usize = meta.dim as usize;
        let mut scratch = KeyScratch::new(&self.scope);

        if meta.count <= EXACT_SCAN_THRESHOLD {
            return self.exact_scan_filtered(
                kv,
                &mut scratch,
                dim_usize,
                meta.metric,
                &qv,
                limit,
                &mut predicate,
            );
        }

        let Some(entry_point) = meta.entry_point else {
            return Ok(Vec::new());
        };

        let mut neighbors_buf: Vec<u64> = Vec::with_capacity(HNSW_M_MAX0 + 1);
        let ef = effective_ef_search(meta.count, limit);
        let mut distances = QueryDistances::new(qv, meta.metric);
        let curr_ep = self.greedy_descend_zerocopy(
            kv,
            &mut scratch,
            &mut neighbors_buf,
            &mut distances,
            entry_point,
            meta.max_level,
        )?;
        let mut hits = self.search_base_filtered_zerocopy(
            kv,
            &mut scratch,
            &mut neighbors_buf,
            distances,
            curr_ep,
            ef,
            &mut predicate,
        )?;

        hits.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        hits.truncate(limit);

        Ok(hits
            .into_iter()
            .map(|(internal_dist, doc_id)| to_vector_hit(doc_id, meta.metric, internal_dist))
            .collect())
    }
}
