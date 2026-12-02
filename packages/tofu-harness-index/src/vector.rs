//! Transactional KV-backed pure-Rust HNSW dense vector ANN index + exact linear scan.
//!
//! # Responsibility
//!
//! Stores dense fixed-dimension `f32` embeddings and a complete Malkov & Yashunin (2018)
//! Hierarchical Navigable Small World (HNSW) graph entirely inside ordered KV pairs under
//! an [`IndexScope`] prefix.
//!
//! # Key Layout
//!
//! All keys share the scope prefix `<prefix>` and are 100% disjoint from BM25 keys:
//! - `<prefix>/vmeta` -> 31-byte binary [`VectorIndexMeta`]
//! - `<prefix>/vid/<doc_id>` -> 8-byte LE `u64` internal node id
//! - `<prefix>/vdoc/<u64_be>` -> UTF-8 `doc_id`
//! - `<prefix>/vvec/<u64_be>` -> `4-byte LE f32 (L2 norm) || dim * 4-byte LE f32`
//! - `<prefix>/vnode/<u64_be>/<level: u8>` -> `neighbors.len() * 8` bytes LE (`Vec<u64>`)
//!
//! # Algorithmic Invariants
//!
//! - **Deterministic HNSW layout**: node layer assignment is derived deterministically from
//!   `BLAKE3(doc_id)` (`floor(-ln(u) / ln(M))`), and all heap/result tie-breaks use canonical
//!   node/document IDs so identical insertion streams produce identical graphs and rankings.
//! - **Exact small-corpus fast-path**: queries over `<= 256` vectors execute a zero-overhead
//!   exact linear scan (100% recall), while `upsert_vector` continuously maintains the HNSW
//!   graph from the very first vector so scaling past 256 vectors is seamless.
//! - **Heuristic diversity pruning (Algorithm 4)**: neighbor selection uses Malkov & Yashunin's
//!   diversity heuristic with `keepPrunedConnections = true`, preserving inter-cluster bridges
//!   for high Recall@10 on clustered embeddings.
//! - **Zero persistent RAM sidecar state**: ephemeral per-call decode caches live strictly on
//!   the stack for the duration of a single operation and are dropped on return.

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::kv::{KvRead, KvWrite};
use crate::{validate_doc_id, IndexError, IndexScope};

/// Protocol-standard HNSW max bidirectional links per node on layers `>= 1`.
pub const HNSW_M: usize = 16;

/// Protocol-standard HNSW max bidirectional links per node on base layer `0` (`2 * M`).
pub const HNSW_M_MAX0: usize = 32;

/// Protocol-standard HNSW dynamic candidate beam width during graph construction.
pub const HNSW_EF_CONSTRUCTION: usize = 64;

/// Protocol-standard HNSW minimum dynamic candidate beam width during search.
pub const HNSW_EF_SEARCH: usize = 64;

/// Vector count at or below which queries take the exact linear scan fast-path (100% recall).
pub const EXACT_SCAN_THRESHOLD: u64 = 256;

const VMETA_ENCODED_LEN: usize = 31;

/// Supported dense vector distance metrics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DistanceMetric {
    /// Cosine distance (`1.0 - cosine_similarity`), invariant to positive vector scaling.
    Cosine,
    /// Negative inner product (`-dot(a, b)`), suited for MIPS / normalized embeddings.
    DotProduct,
    /// Euclidean (L2) distance (`sqrt(sum((a_i - b_i)^2))`).
    L2,
}

impl DistanceMetric {
    #[inline]
    fn to_tag(self) -> u8 {
        match self {
            Self::Cosine => 0,
            Self::DotProduct => 1,
            Self::L2 => 2,
        }
    }

    #[inline]
    fn from_tag(tag: u8) -> Result<Self, IndexError> {
        match tag {
            0 => Ok(Self::Cosine),
            1 => Ok(Self::DotProduct),
            2 => Ok(Self::L2),
            other => Err(IndexError::Codec(format!(
                "unknown vector distance metric tag: {other}"
            ))),
        }
    }
}

/// Vector index metadata persisted at `<prefix>/vmeta`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct VectorIndexMeta {
    pub dim: u32,
    pub metric: DistanceMetric,
    pub entry_point: Option<u64>,
    pub max_level: u8,
    pub next_internal_id: u64,
    pub count: u64,
}

impl VectorIndexMeta {
    fn encode(&self) -> Vec<u8> {
        let mut buf = Vec::with_capacity(VMETA_ENCODED_LEN);
        buf.extend_from_slice(&self.dim.to_le_bytes());
        buf.push(self.metric.to_tag());
        match self.entry_point {
            Some(ep) => {
                buf.push(1);
                buf.extend_from_slice(&ep.to_le_bytes());
            }
            None => {
                buf.push(0);
                buf.extend_from_slice(&0u64.to_le_bytes());
            }
        }
        buf.push(self.max_level);
        buf.extend_from_slice(&self.next_internal_id.to_le_bytes());
        buf.extend_from_slice(&self.count.to_le_bytes());
        buf
    }

    fn decode(bytes: &[u8]) -> Result<Self, IndexError> {
        if bytes.len() != VMETA_ENCODED_LEN {
            return Err(IndexError::Codec(format!(
                "expected {VMETA_ENCODED_LEN} bytes for VectorIndexMeta, got {}",
                bytes.len()
            )));
        }
        let dim = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        if dim == 0 {
            return Err(IndexError::Codec(
                "VectorIndexMeta has zero dimension".to_string(),
            ));
        }
        let metric = DistanceMetric::from_tag(bytes[4])?;
        let has_ep = bytes[5];
        let ep_raw = u64::from_le_bytes([
            bytes[6], bytes[7], bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13],
        ]);
        let entry_point = match has_ep {
            0 => None,
            1 => Some(ep_raw),
            other => {
                return Err(IndexError::Codec(format!(
                    "invalid entry_point presence flag: {other}"
                )));
            }
        };
        let max_level = bytes[14];
        let next_internal_id = u64::from_le_bytes([
            bytes[15], bytes[16], bytes[17], bytes[18], bytes[19], bytes[20], bytes[21], bytes[22],
        ]);
        let count = u64::from_le_bytes([
            bytes[23], bytes[24], bytes[25], bytes[26], bytes[27], bytes[28], bytes[29], bytes[30],
        ]);
        Ok(Self {
            dim,
            metric,
            entry_point,
            max_level,
            next_internal_id,
            count,
        })
    }
}

/// Ranked vector similarity search hit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VectorHit {
    pub doc_id: String,
    /// Similarity score where HIGHER is better:
    /// - `Cosine`: cosine similarity in `[-1.0, 1.0]`
    /// - `DotProduct`: inner product `a · b`
    /// - `L2`: `1.0 / (1.0 + euclidean_distance)` in `(0.0, 1.0]`
    pub score: f32,
    /// Metric distance where LOWER is closer:
    /// - `Cosine`: `1.0 - cosine_similarity` in `[0.0, 2.0]`
    /// - `DotProduct`: `-dot(a, b)`
    /// - `L2`: Euclidean distance `sqrt(sum((a_i - b_i)^2))`
    pub distance: f32,
}

/// Decoded vector payload cached ephemerally during a single operation.
#[derive(Debug, Clone)]
struct StoredVector {
    norm: f32,
    values: Vec<f32>,
}

/// Stateless handle to a KV-backed HNSW vector index scoped to an [`IndexScope`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VectorIndex {
    scope: IndexScope,
    metric: DistanceMetric,
}

impl VectorIndex {
    /// Creates a vector index handle under `scope` using `metric`.
    pub fn new(scope: IndexScope, metric: DistanceMetric) -> Self {
        Self { scope, metric }
    }

    /// Creates a cosine-similarity vector index handle under `scope`.
    pub fn cosine(scope: IndexScope) -> Self {
        Self::new(scope, DistanceMetric::Cosine)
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
    fn vmeta_key(&self) -> Vec<u8> {
        self.scope.join_key(b"vmeta")
    }

    #[inline]
    fn vid_key(&self, doc_id: &str) -> Vec<u8> {
        self.scope.join_key2(b"vid/", doc_id.as_bytes())
    }

    #[inline]
    fn vdoc_prefix(&self) -> Vec<u8> {
        self.scope.join_key(b"vdoc/")
    }

    #[inline]
    fn vdoc_key(&self, internal_id: u64) -> Vec<u8> {
        self.scope.join_key2(b"vdoc/", &internal_id.to_be_bytes())
    }

    #[inline]
    fn vvec_prefix(&self) -> Vec<u8> {
        self.scope.join_key(b"vvec/")
    }

    #[inline]
    fn vvec_key(&self, internal_id: u64) -> Vec<u8> {
        self.scope.join_key2(b"vvec/", &internal_id.to_be_bytes())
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

    #[inline]
    fn vnode_key(&self, internal_id: u64, level: u8) -> Vec<u8> {
        let prefix = self.scope.as_bytes();
        let mut out = Vec::with_capacity(prefix.len() + 1 + 6 + 8 + 1 + 1);
        out.extend_from_slice(prefix);
        out.push(b'/');
        out.extend_from_slice(b"vnode/");
        out.extend_from_slice(&internal_id.to_be_bytes());
        out.push(b'/');
        out.push(level);
        out
    }

    /// Reads the persisted [`VectorIndexMeta`], or `None` if no vectors are indexed.
    pub fn metadata<K: KvRead + ?Sized>(
        &self,
        kv: &K,
    ) -> Result<Option<VectorIndexMeta>, IndexError> {
        match kv.get(&self.vmeta_key())? {
            None => Ok(None),
            Some(bytes) => Ok(Some(VectorIndexMeta::decode(&bytes)?)),
        }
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
        if let Some(existing_meta) = self.metadata(kv)? {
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

        // If `doc_id` already exists, cleanly remove the old graph node before re-linking.
        let preserved_next_id = if kv.get(&self.vid_key(doc_id))?.is_some() {
            let prev_next = self.metadata(kv)?.map(|m| m.next_internal_id);
            self.delete_vector(kv, doc_id)?;
            prev_next
        } else {
            None
        };

        let mut meta = match self.metadata(kv)? {
            Some(m) => m,
            None => VectorIndexMeta {
                dim,
                metric: self.metric,
                entry_point: None,
                max_level: 0,
                next_internal_id: preserved_next_id.unwrap_or(1),
                count: 0,
            },
        };

        let new_id = meta.next_internal_id;
        meta.next_internal_id = meta
            .next_internal_id
            .checked_add(1)
            .ok_or_else(|| IndexError::Codec("vector internal ID counter overflow".to_string()))?;

        let node_level = Self::level_for_doc_id(doc_id);
        let norm = l2_norm(vector);
        let encoded_vec = encode_stored_vector(norm, vector);

        kv.put(self.vid_key(doc_id), new_id.to_le_bytes().to_vec())?;
        kv.put(self.vdoc_key(new_id), doc_id.as_bytes().to_vec())?;
        kv.put(self.vvec_key(new_id), encoded_vec)?;

        let Some(entry_point) = meta.entry_point else {
            for lc in 0..=node_level {
                kv.put(self.vnode_key(new_id, lc), Vec::new())?;
            }
            meta.entry_point = Some(new_id);
            meta.max_level = node_level;
            meta.count = 1;
            kv.put(self.vmeta_key(), meta.encode())?;
            return Ok(());
        };

        let dim_usize = meta.dim as usize;
        let mut cache: HashMap<u64, Option<StoredVector>> = HashMap::new();
        cache.insert(
            new_id,
            Some(StoredVector {
                norm,
                values: vector.to_vec(),
            }),
        );

        // Phase 1: Greedy descent from top layer down to `node_level + 1`.
        let mut curr_ep = entry_point;
        if meta.max_level > node_level {
            curr_ep = self.greedy_descend(
                kv,
                &mut cache,
                dim_usize,
                meta.metric,
                vector,
                norm,
                curr_ep,
                meta.max_level,
                node_level + 1,
            )?;
        }

        // Phase 2: Beam search and heuristic bidirectional linking on layers `min(L, max_level)..=0`.
        let connect_top = node_level.min(meta.max_level);
        for lc in (0..=connect_top).rev() {
            let candidates = self.search_layer(
                kv,
                &mut cache,
                dim_usize,
                meta.metric,
                vector,
                norm,
                curr_ep,
                HNSW_EF_CONSTRUCTION,
                lc,
            )?;

            let m_max = max_links_for_level(lc);
            let neighbors = self.select_neighbors_heuristic(
                kv,
                &mut cache,
                dim_usize,
                meta.metric,
                &candidates,
                m_max,
            )?;

            kv.put(self.vnode_key(new_id, lc), encode_neighbors(&neighbors))?;

            for &nb_id in &neighbors {
                let mut nb_links = self.get_neighbors(kv, nb_id, lc)?;
                if !nb_links.contains(&new_id) {
                    nb_links.push(new_id);
                }
                if nb_links.len() > m_max {
                    nb_links = self.prune_neighbors_for_node(
                        kv,
                        &mut cache,
                        dim_usize,
                        meta.metric,
                        nb_id,
                        &nb_links,
                        m_max,
                    )?;
                }
                kv.put(self.vnode_key(nb_id, lc), encode_neighbors(&nb_links))?;
            }

            if let Some(&(_, closest_id)) = candidates.first() {
                curr_ep = closest_id;
            }
        }

        // Phase 3: Promote `new_id` if its deterministic level exceeds the current graph height.
        if node_level > meta.max_level {
            for lc in (meta.max_level + 1)..=node_level {
                kv.put(self.vnode_key(new_id, lc), Vec::new())?;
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

        // Read every layer belonging to `del_id`.
        let node_prefix = self.vnode_node_prefix(del_id);
        let layer_entries = kv.scan_prefix(&node_prefix)?;
        let mut deleted_layers: Vec<(u8, Vec<u64>)> = Vec::with_capacity(layer_entries.len());
        for (key, val) in layer_entries {
            if key.len() != node_prefix.len() + 1 {
                return Err(IndexError::Codec(
                    "malformed vnode key length during delete".to_string(),
                ));
            }
            let lc = key[node_prefix.len()];
            let neighbors = decode_neighbors(&val)?;
            deleted_layers.push((lc, neighbors));
        }

        // Delete the node's own keys first so subsequent live checks recognize `del_id` as gone.
        for &(lc, _) in &deleted_layers {
            kv.delete(&self.vnode_key(del_id, lc))?;
        }
        kv.delete(&self.vid_key(doc_id))?;
        kv.delete(&self.vdoc_key(del_id))?;
        kv.delete(&self.vvec_key(del_id))?;

        let dim_usize = meta.dim as usize;
        let mut cache: HashMap<u64, Option<StoredVector>> = HashMap::new();
        let mut top_layer_live_peer: Option<u64> = None;

        // Clean back-links and perform 1-hop neighborhood repair on each layer.
        for (lc, del_neighbors) in deleted_layers {
            let mut live_peers = Vec::new();
            for nb_id in del_neighbors {
                if nb_id == del_id {
                    continue;
                }
                if self
                    .ensure_vector_loaded(kv, &mut cache, dim_usize, nb_id)?
                    && !live_peers.contains(&nb_id)
                {
                    live_peers.push(nb_id);
                }
            }
            if lc == meta.max_level && top_layer_live_peer.is_none() {
                top_layer_live_peer = live_peers.first().copied();
            }

            let m_max = max_links_for_level(lc);
            for &nb_id in &live_peers {
                let mut nb_links = self.get_neighbors(kv, nb_id, lc)?;
                nb_links.retain(|&id| id != del_id);

                // Reconnect `nb_id` to surviving 1-hop peers so deleting a bridge node never
                // fragments the graph.
                if nb_links.len() < m_max && live_peers.len() > 1 {
                    let mut candidate_set = nb_links.clone();
                    for &peer_id in &live_peers {
                        if peer_id != nb_id && !candidate_set.contains(&peer_id) {
                            candidate_set.push(peer_id);
                        }
                    }
                    if candidate_set.len() > m_max {
                        nb_links = self.prune_neighbors_for_node(
                            kv,
                            &mut cache,
                            dim_usize,
                            meta.metric,
                            nb_id,
                            &candidate_set,
                            m_max,
                        )?;
                    } else {
                        nb_links = candidate_set;
                    }
                }

                kv.put(self.vnode_key(nb_id, lc), encode_neighbors(&nb_links))?;
            }
        }

        meta.count = meta.count.saturating_sub(1);
        if meta.count == 0 {
            kv.delete(&self.vmeta_key())?;
            return Ok(true);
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
    /// traversal above `256`. Resolves document IDs only for the final top-`limit` hits.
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
        if meta.dim as usize != query.len() {
            return Err(IndexError::DimensionMismatch {
                expected: meta.dim as usize,
                actual: query.len(),
            });
        }
        if meta.metric != self.metric {
            return Err(IndexError::MetricMismatch {
                expected: meta.metric,
                actual: self.metric,
            });
        }

        let query_norm = l2_norm(query);

        if meta.count <= EXACT_SCAN_THRESHOLD {
            return self.exact_scan_filtered(
                kv,
                meta.dim as usize,
                meta.metric,
                query,
                query_norm,
                limit,
                &mut |_| Ok(true),
            );
        }

        let Some(entry_point) = meta.entry_point else {
            return Ok(Vec::new());
        };

        let dim_usize = meta.dim as usize;
        let mut cache: HashMap<u64, Option<StoredVector>> = HashMap::new();

        let curr_ep = if meta.max_level > 0 {
            self.greedy_descend(
                kv,
                &mut cache,
                dim_usize,
                meta.metric,
                query,
                query_norm,
                entry_point,
                meta.max_level,
                1,
            )?
        } else {
            entry_point
        };

        let ef = HNSW_EF_SEARCH.max(limit);
        let raw_hits = self.search_layer(
            kv,
            &mut cache,
            dim_usize,
            meta.metric,
            query,
            query_norm,
            curr_ep,
            ef,
            0,
        )?;

        let mut hits: Vec<(f32, String)> = Vec::with_capacity(limit.min(raw_hits.len()));
        for (dist, internal_id) in raw_hits.into_iter().take(limit) {
            let doc_id = self.get_doc_id(kv, internal_id)?;
            hits.push((dist, doc_id));
        }
        hits.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

        Ok(hits
            .into_iter()
            .map(|(internal_dist, doc_id)| to_vector_hit(doc_id, meta.metric, internal_dist))
            .collect())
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
        if meta.dim as usize != query.len() {
            return Err(IndexError::DimensionMismatch {
                expected: meta.dim as usize,
                actual: query.len(),
            });
        }
        if meta.metric != self.metric {
            return Err(IndexError::MetricMismatch {
                expected: meta.metric,
                actual: self.metric,
            });
        }

        let query_norm = l2_norm(query);

        if meta.count <= EXACT_SCAN_THRESHOLD {
            return self.exact_scan_filtered(
                kv,
                meta.dim as usize,
                meta.metric,
                query,
                query_norm,
                limit,
                &mut predicate,
            );
        }

        let Some(entry_point) = meta.entry_point else {
            return Ok(Vec::new());
        };

        let dim_usize = meta.dim as usize;
        let mut cache: HashMap<u64, Option<StoredVector>> = HashMap::new();

        let curr_ep = if meta.max_level > 0 {
            self.greedy_descend(
                kv,
                &mut cache,
                dim_usize,
                meta.metric,
                query,
                query_norm,
                entry_point,
                meta.max_level,
                1,
            )?
        } else {
            entry_point
        };

        let ef = HNSW_EF_SEARCH.max(limit);
        let raw_hits = self.search_layer_filtered(
            kv,
            &mut cache,
            dim_usize,
            meta.metric,
            query,
            query_norm,
            curr_ep,
            ef,
            0,
            &mut predicate,
        )?;

        let mut hits: Vec<(f32, String)> = Vec::with_capacity(raw_hits.len());
        for (dist, doc_id) in raw_hits {
            hits.push((dist, doc_id));
        }
        hits.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        hits.truncate(limit);

        Ok(hits
            .into_iter()
            .map(|(internal_dist, doc_id)| to_vector_hit(doc_id, meta.metric, internal_dist))
            .collect())
    }

    #[allow(clippy::too_many_arguments)]
    fn exact_scan_filtered<K, F>(
        &self,
        kv: &K,
        dim: usize,
        metric: DistanceMetric,
        query: &[f32],
        query_norm: f32,
        limit: usize,
        predicate: &mut F,
    ) -> Result<Vec<VectorHit>, IndexError>
    where
        K: KvRead + ?Sized,
        F: FnMut(&str) -> Result<bool, IndexError>,
    {
        let prefix = self.vvec_prefix();
        let rows = kv.scan_prefix(&prefix)?;
        let mut scored: Vec<(f32, String)> = Vec::new();

        for (key, val) in rows {
            if key.len() != prefix.len() + 8 {
                return Err(IndexError::Codec(
                    "malformed vvec key length during exact scan".to_string(),
                ));
            }
            let mut id_bytes = [0u8; 8];
            id_bytes.copy_from_slice(&key[prefix.len()..]);
            let internal_id = u64::from_be_bytes(id_bytes);

            let doc_id = self.get_doc_id(kv, internal_id)?;
            if !predicate(&doc_id)? {
                continue;
            }

            let stored = decode_stored_vector(&val, dim)?;
            let dist = metric_distance(metric, query, query_norm, &stored.values, stored.norm);
            scored.push((dist, doc_id));
        }

        scored.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        scored.truncate(limit);

        Ok(scored
            .into_iter()
            .map(|(internal_dist, doc_id)| to_vector_hit(doc_id, metric, internal_dist))
            .collect())
    }

    #[allow(clippy::too_many_arguments)]
    fn greedy_descend<K: KvRead + ?Sized>(
        &self,
        kv: &K,
        cache: &mut HashMap<u64, Option<StoredVector>>,
        dim: usize,
        metric: DistanceMetric,
        query: &[f32],
        query_norm: f32,
        start_ep: u64,
        from_level: u8,
        to_level: u8,
    ) -> Result<u64, IndexError> {
        let mut curr_id = start_ep;
        let mut curr_dist = self
            .distance_to_node(kv, cache, dim, metric, query, query_norm, curr_id)?
            .unwrap_or(f32::INFINITY);

        for lc in (to_level..=from_level).rev() {
            loop {
                let neighbors = self.get_neighbors(kv, curr_id, lc)?;
                let mut best_id = curr_id;
                let mut best_dist = curr_dist;
                for nb_id in neighbors {
                    let Some(d) =
                        self.distance_to_node(kv, cache, dim, metric, query, query_norm, nb_id)?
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

    #[allow(clippy::too_many_arguments)]
    fn search_layer<K: KvRead + ?Sized>(
        &self,
        kv: &K,
        cache: &mut HashMap<u64, Option<StoredVector>>,
        dim: usize,
        metric: DistanceMetric,
        query: &[f32],
        query_norm: f32,
        entry_point: u64,
        ef: usize,
        level: u8,
    ) -> Result<Vec<(f32, u64)>, IndexError> {
        let mut visited: HashSet<u64> = HashSet::with_capacity(ef.saturating_mul(2));
        let mut candidates: BinaryHeap<MinCand> = BinaryHeap::new();
        let mut results: BinaryHeap<MaxCand> = BinaryHeap::new();

        if let Some(ep_dist) =
            self.distance_to_node(kv, cache, dim, metric, query, query_norm, entry_point)?
        {
            visited.insert(entry_point);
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
            if curr.dist > farthest && results.len() >= ef {
                break;
            }

            let neighbors = self.get_neighbors(kv, curr.id, level)?;
            for nb_id in neighbors {
                if !visited.insert(nb_id) {
                    continue;
                }
                let Some(d) =
                    self.distance_to_node(kv, cache, dim, metric, query, query_norm, nb_id)?
                else {
                    continue;
                };
                let farthest = results.peek().map(|r| r.dist).unwrap_or(f32::INFINITY);
                if d < farthest || results.len() < ef {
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

    #[allow(clippy::too_many_arguments)]
    fn search_layer_filtered<K, F>(
        &self,
        kv: &K,
        cache: &mut HashMap<u64, Option<StoredVector>>,
        dim: usize,
        metric: DistanceMetric,
        query: &[f32],
        query_norm: f32,
        entry_point: u64,
        ef: usize,
        level: u8,
        predicate: &mut F,
    ) -> Result<Vec<(f32, String)>, IndexError>
    where
        K: KvRead + ?Sized,
        F: FnMut(&str) -> Result<bool, IndexError>,
    {
        let mut visited: HashSet<u64> = HashSet::with_capacity(ef.saturating_mul(2));
        let mut candidates: BinaryHeap<MinCand> = BinaryHeap::new();
        let mut matched: BinaryHeap<MaxCand> = BinaryHeap::new();
        let mut doc_ids: HashMap<u64, String> = HashMap::new();

        if let Some(ep_dist) =
            self.distance_to_node(kv, cache, dim, metric, query, query_norm, entry_point)?
        {
            visited.insert(entry_point);
            candidates.push(MinCand {
                dist: ep_dist,
                id: entry_point,
            });
            let ep_doc = self.get_doc_id(kv, entry_point)?;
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
            if curr.dist > farthest && matched.len() >= ef {
                break;
            }

            let neighbors = self.get_neighbors(kv, curr.id, level)?;
            for nb_id in neighbors {
                if !visited.insert(nb_id) {
                    continue;
                }
                let Some(d) =
                    self.distance_to_node(kv, cache, dim, metric, query, query_norm, nb_id)?
                else {
                    continue;
                };
                let farthest = matched.peek().map(|r| r.dist).unwrap_or(f32::INFINITY);
                if d < farthest || matched.len() < ef {
                    candidates.push(MinCand { dist: d, id: nb_id });
                    let nb_doc = self.get_doc_id(kv, nb_id)?;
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
    fn select_neighbors_heuristic<K: KvRead + ?Sized>(
        &self,
        kv: &K,
        cache: &mut HashMap<u64, Option<StoredVector>>,
        dim: usize,
        metric: DistanceMetric,
        sorted_candidates: &[(f32, u64)],
        max_m: usize,
    ) -> Result<Vec<u64>, IndexError> {
        if sorted_candidates.is_empty() || max_m == 0 {
            return Ok(Vec::new());
        }

        // Pre-populate the stack cache so pairwise checks borrow immutably with zero clones.
        for &(_, cand_id) in sorted_candidates {
            self.ensure_vector_loaded(kv, cache, dim, cand_id)?;
        }

        let mut selected: Vec<(f32, u64)> = Vec::with_capacity(max_m);
        let mut discarded: Vec<(f32, u64)> = Vec::new();

        for &(cand_dist, cand_id) in sorted_candidates {
            if selected.len() >= max_m {
                break;
            }
            let Some(Some(cand_vec)) = cache.get(&cand_id) else {
                continue;
            };

            let mut diverse = true;
            for &(_, sel_id) in &selected {
                if let Some(Some(sel_vec)) = cache.get(&sel_id) {
                    let inter_dist = metric_distance(
                        metric,
                        &cand_vec.values,
                        cand_vec.norm,
                        &sel_vec.values,
                        sel_vec.norm,
                    );
                    if inter_dist < cand_dist {
                        diverse = false;
                        break;
                    }
                }
            }

            if diverse {
                selected.push((cand_dist, cand_id));
            } else {
                discarded.push((cand_dist, cand_id));
            }
        }

        // `keepPrunedConnections = true`: fill remaining slots with closest discarded candidates.
        for &(cand_dist, cand_id) in &discarded {
            if selected.len() >= max_m {
                break;
            }
            selected.push((cand_dist, cand_id));
        }

        Ok(selected.into_iter().map(|(_, id)| id).collect())
    }

    #[allow(clippy::too_many_arguments)]
    fn prune_neighbors_for_node<K: KvRead + ?Sized>(
        &self,
        kv: &K,
        cache: &mut HashMap<u64, Option<StoredVector>>,
        dim: usize,
        metric: DistanceMetric,
        owner_id: u64,
        candidate_ids: &[u64],
        max_m: usize,
    ) -> Result<Vec<u64>, IndexError> {
        if !self.ensure_vector_loaded(kv, cache, dim, owner_id)? {
            return Ok(Vec::new());
        }
        for &cid in candidate_ids {
            if cid != owner_id {
                self.ensure_vector_loaded(kv, cache, dim, cid)?;
            }
        }

        let Some(Some(owner_vec)) = cache.get(&owner_id) else {
            return Ok(Vec::new());
        };

        let mut scored: Vec<(f32, u64)> = Vec::with_capacity(candidate_ids.len());
        let mut seen: HashSet<u64> = HashSet::with_capacity(candidate_ids.len());
        for &cid in candidate_ids {
            if cid == owner_id || !seen.insert(cid) {
                continue;
            }
            if let Some(Some(cvec)) = cache.get(&cid) {
                let d = metric_distance(
                    metric,
                    &owner_vec.values,
                    owner_vec.norm,
                    &cvec.values,
                    cvec.norm,
                );
                scored.push((d, cid));
            }
        }
        scored.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

        self.select_neighbors_heuristic(kv, cache, dim, metric, &scored, max_m)
    }

    fn find_highest_level_node<K: KvRead + ?Sized>(
        &self,
        kv: &K,
    ) -> Result<(Option<u64>, u8), IndexError> {
        let prefix = self.vdoc_prefix();
        let rows = kv.scan_prefix(&prefix)?;
        let mut best: Option<(u8, u64)> = None;

        for (key, val) in rows {
            if key.len() != prefix.len() + 8 {
                return Err(IndexError::Codec(
                    "malformed vdoc key length during entry point scan".to_string(),
                ));
            }
            let mut id_bytes = [0u8; 8];
            id_bytes.copy_from_slice(&key[prefix.len()..]);
            let id = u64::from_be_bytes(id_bytes);
            let doc_id = std::str::from_utf8(&val)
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
        }

        Ok(match best {
            Some((level, id)) => (Some(id), level),
            None => (None, 0),
        })
    }

    fn get_doc_id<K: KvRead + ?Sized>(
        &self,
        kv: &K,
        internal_id: u64,
    ) -> Result<String, IndexError> {
        let Some(bytes) = kv.get(&self.vdoc_key(internal_id))? else {
            return Err(IndexError::Codec(format!(
                "missing vdoc entry for internal vector id {internal_id}"
            )));
        };
        String::from_utf8(bytes)
            .map_err(|e| IndexError::Codec(format!("non-UTF8 vdoc for id {internal_id}: {e}")))
    }

    fn get_neighbors<K: KvRead + ?Sized>(
        &self,
        kv: &K,
        internal_id: u64,
        level: u8,
    ) -> Result<Vec<u64>, IndexError> {
        match kv.get(&self.vnode_key(internal_id, level))? {
            None => Ok(Vec::new()),
            Some(bytes) => decode_neighbors(&bytes),
        }
    }

    fn ensure_vector_loaded<K: KvRead + ?Sized>(
        &self,
        kv: &K,
        cache: &mut HashMap<u64, Option<StoredVector>>,
        dim: usize,
        internal_id: u64,
    ) -> Result<bool, IndexError> {
        if let Some(entry) = cache.get(&internal_id) {
            return Ok(entry.is_some());
        }
        match kv.get(&self.vvec_key(internal_id))? {
            None => {
                cache.insert(internal_id, None);
                Ok(false)
            }
            Some(bytes) => {
                let stored = decode_stored_vector(&bytes, dim)?;
                cache.insert(internal_id, Some(stored));
                Ok(true)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn distance_to_node<K: KvRead + ?Sized>(
        &self,
        kv: &K,
        cache: &mut HashMap<u64, Option<StoredVector>>,
        dim: usize,
        metric: DistanceMetric,
        query: &[f32],
        query_norm: f32,
        internal_id: u64,
    ) -> Result<Option<f32>, IndexError> {
        if !self.ensure_vector_loaded(kv, cache, dim, internal_id)? {
            return Ok(None);
        }
        let Some(Some(stored)) = cache.get(&internal_id) else {
            return Ok(None);
        };
        Ok(Some(metric_distance(
            metric,
            query,
            query_norm,
            &stored.values,
            stored.norm,
        )))
    }
}

#[inline]
fn max_links_for_level(level: u8) -> usize {
    if level == 0 {
        HNSW_M_MAX0
    } else {
        HNSW_M
    }
}

/// Validates that `v` is non-empty and contains exclusively finite `f32` values.
pub(crate) fn validate_vector(v: &[f32]) -> Result<(), IndexError> {
    if v.is_empty() {
        return Err(IndexError::InvalidVector(
            "vector must not be empty".to_string(),
        ));
    }
    if v.iter().any(|x| !x.is_finite()) {
        return Err(IndexError::InvalidVector(
            "vector must contain only finite f32 values".to_string(),
        ));
    }
    Ok(())
}

/// Chunked 4-way unrolled dot product designed for LLVM auto-SIMD vectorization.
#[inline]
pub fn dot_product(a: &[f32], b: &[f32]) -> f32 {
    let chunks_a = a.chunks_exact(4);
    let chunks_b = b.chunks_exact(4);
    let rem_a = chunks_a.remainder();
    let rem_b = chunks_b.remainder();

    let mut acc0 = 0.0_f32;
    let mut acc1 = 0.0_f32;
    let mut acc2 = 0.0_f32;
    let mut acc3 = 0.0_f32;

    for (ca, cb) in chunks_a.zip(chunks_b) {
        acc0 += ca[0] * cb[0];
        acc1 += ca[1] * cb[1];
        acc2 += ca[2] * cb[2];
        acc3 += ca[3] * cb[3];
    }

    let mut sum = (acc0 + acc1) + (acc2 + acc3);
    for (&x, &y) in rem_a.iter().zip(rem_b.iter()) {
        sum += x * y;
    }
    sum
}

/// Chunked 4-way unrolled squared Euclidean distance (`sum((a_i - b_i)^2)`).
#[inline]
pub fn l2_squared(a: &[f32], b: &[f32]) -> f32 {
    let chunks_a = a.chunks_exact(4);
    let chunks_b = b.chunks_exact(4);
    let rem_a = chunks_a.remainder();
    let rem_b = chunks_b.remainder();

    let mut acc0 = 0.0_f32;
    let mut acc1 = 0.0_f32;
    let mut acc2 = 0.0_f32;
    let mut acc3 = 0.0_f32;

    for (ca, cb) in chunks_a.zip(chunks_b) {
        let d0 = ca[0] - cb[0];
        let d1 = ca[1] - cb[1];
        let d2 = ca[2] - cb[2];
        let d3 = ca[3] - cb[3];
        acc0 += d0 * d0;
        acc1 += d1 * d1;
        acc2 += d2 * d2;
        acc3 += d3 * d3;
    }

    let mut sum = (acc0 + acc1) + (acc2 + acc3);
    for (&x, &y) in rem_a.iter().zip(rem_b.iter()) {
        let d = x - y;
        sum += d * d;
    }
    sum
}

/// Computes the Euclidean L2 norm of `v`.
#[inline]
pub fn l2_norm(v: &[f32]) -> f32 {
    dot_product(v, v).sqrt()
}

/// Computes cosine distance (`1.0 - cosine_similarity`) in `[0.0, 2.0]` using cached L2 norms.
///
/// Zero-norm vectors cleanly yield distance `1.0` (similarity `0.0`) without `NaN`.
#[inline]
pub fn cosine_distance(a: &[f32], norm_a: f32, b: &[f32], norm_b: f32) -> f32 {
    let denom = norm_a * norm_b;
    if denom == 0.0 {
        1.0
    } else {
        1.0 - (dot_product(a, b) / denom).clamp(-1.0, 1.0)
    }
}

#[inline]
fn metric_distance(
    metric: DistanceMetric,
    a: &[f32],
    norm_a: f32,
    b: &[f32],
    norm_b: f32,
) -> f32 {
    match metric {
        DistanceMetric::Cosine => cosine_distance(a, norm_a, b, norm_b),
        DistanceMetric::DotProduct => -dot_product(a, b),
        DistanceMetric::L2 => l2_squared(a, b),
    }
}

#[inline]
fn to_vector_hit(doc_id: String, metric: DistanceMetric, internal_dist: f32) -> VectorHit {
    match metric {
        DistanceMetric::Cosine => {
            let distance = internal_dist.max(0.0);
            let score = (1.0 - distance).clamp(-1.0, 1.0);
            VectorHit {
                doc_id,
                score,
                distance,
            }
        }
        DistanceMetric::DotProduct => VectorHit {
            doc_id,
            score: -internal_dist,
            distance: internal_dist,
        },
        DistanceMetric::L2 => {
            let euclid = internal_dist.max(0.0).sqrt();
            VectorHit {
                doc_id,
                score: 1.0 / (1.0 + euclid),
                distance: euclid,
            }
        }
    }
}

fn encode_stored_vector(norm: f32, values: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + values.len() * 4);
    out.extend_from_slice(&norm.to_le_bytes());
    for &x in values {
        out.extend_from_slice(&x.to_le_bytes());
    }
    out
}

fn decode_stored_vector(bytes: &[u8], expected_dim: usize) -> Result<StoredVector, IndexError> {
    let expected_len = 4usize
        .checked_add(expected_dim.saturating_mul(4))
        .ok_or_else(|| IndexError::Codec("vector byte length overflow".to_string()))?;
    if bytes.len() != expected_len {
        return Err(IndexError::Codec(format!(
            "expected {expected_len} bytes for {expected_dim}-dim vector, got {}",
            bytes.len()
        )));
    }
    let norm = f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    if !norm.is_finite() || norm < 0.0 {
        return Err(IndexError::Codec("corrupted cached L2 norm".to_string()));
    }
    let mut values = Vec::with_capacity(expected_dim);
    for chunk in bytes[4..].chunks_exact(4) {
        let v = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        if !v.is_finite() {
            return Err(IndexError::Codec(
                "corrupted non-finite f32 in stored vector".to_string(),
            ));
        }
        values.push(v);
    }
    Ok(StoredVector { norm, values })
}

fn encode_neighbors(neighbors: &[u64]) -> Vec<u8> {
    let mut out = Vec::with_capacity(neighbors.len() * 8);
    for &id in neighbors {
        out.extend_from_slice(&id.to_le_bytes());
    }
    out
}

fn decode_neighbors(bytes: &[u8]) -> Result<Vec<u64>, IndexError> {
    if bytes.len() % 8 != 0 {
        return Err(IndexError::Codec(format!(
            "neighbor list byte length {} is not a multiple of 8",
            bytes.len()
        )));
    }
    let mut out = Vec::with_capacity(bytes.len() / 8);
    for chunk in bytes.chunks_exact(8) {
        out.push(u64::from_le_bytes([
            chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
        ]));
    }
    Ok(out)
}

fn decode_u64_le(bytes: &[u8], label: &str) -> Result<u64, IndexError> {
    if bytes.len() != 8 {
        return Err(IndexError::Codec(format!(
            "expected 8 bytes for {label}, got {}",
            bytes.len()
        )));
    }
    let mut arr = [0u8; 8];
    arr.copy_from_slice(bytes);
    Ok(u64::from_le_bytes(arr))
}

/// Min-heap candidate (pops smallest `(dist, id)` first).
#[derive(Debug, Clone, Copy)]
struct MinCand {
    dist: f32,
    id: u64,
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
struct MaxCand {
    dist: f32,
    id: u64,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kv::MemKv;

    fn test_vec_index(metric: DistanceMetric) -> VectorIndex {
        VectorIndex::new(IndexScope::for_tenant("acme", "vecs").unwrap(), metric)
    }

    #[test]
    fn exact_scan_cosine_dot_and_l2() {
        for metric in [
            DistanceMetric::Cosine,
            DistanceMetric::DotProduct,
            DistanceMetric::L2,
        ] {
            let mut kv = MemKv::new();
            let idx = test_vec_index(metric);

            idx.upsert_vector(&mut kv, "north", &[1.0, 0.0, 0.0, 0.0])
                .unwrap();
            idx.upsert_vector(&mut kv, "east", &[0.0, 1.0, 0.0, 0.0])
                .unwrap();
            idx.upsert_vector(
                &mut kv,
                "northeast",
                &[
                    std::f32::consts::FRAC_1_SQRT_2,
                    std::f32::consts::FRAC_1_SQRT_2,
                    0.0,
                    0.0,
                ],
            )
            .unwrap();

            let hits = idx.search_vectors(&kv, &[0.95, 0.05, 0.0, 0.0], 3).unwrap();
            assert_eq!(hits.len(), 3);
            assert_eq!(hits[0].doc_id, "north");
            assert_eq!(hits[1].doc_id, "northeast");
            assert_eq!(hits[2].doc_id, "east");
            assert!(hits[0].score > hits[1].score);
            assert!(hits[1].score > hits[2].score);
        }
    }

    #[test]
    fn dimension_metric_and_non_finite_validation() {
        let mut kv = MemKv::new();
        let idx = test_vec_index(DistanceMetric::Cosine);

        assert!(matches!(
            idx.upsert_vector(&mut kv, "empty", &[]),
            Err(IndexError::InvalidVector(_))
        ));
        assert!(matches!(
            idx.upsert_vector(&mut kv, "nan", &[1.0, f32::NAN]),
            Err(IndexError::InvalidVector(_))
        ));
        assert!(matches!(
            idx.upsert_vector(&mut kv, "inf", &[1.0, f32::INFINITY]),
            Err(IndexError::InvalidVector(_))
        ));

        idx.upsert_vector(&mut kv, "ok", &[1.0, 0.0, 0.0]).unwrap();
        assert!(matches!(
            idx.upsert_vector(&mut kv, "bad_dim", &[1.0, 0.0]),
            Err(IndexError::DimensionMismatch {
                expected: 3,
                actual: 2
            })
        ));

        let l2_idx = test_vec_index(DistanceMetric::L2);
        assert!(matches!(
            l2_idx.search_vectors(&kv, &[1.0, 0.0, 0.0], 5),
            Err(IndexError::MetricMismatch {
                expected: DistanceMetric::Cosine,
                actual: DistanceMetric::L2
            })
        ));
    }

    #[test]
    fn update_and_delete_including_entry_point_and_full_cleanup() {
        let mut kv = MemKv::new();
        let idx = test_vec_index(DistanceMetric::Cosine);

        // Insert enough vectors to have multi-layer HNSW levels.
        for i in 0..40usize {
            let angle = (i as f32) * 0.15;
            idx.upsert_vector(
                &mut kv,
                &format!("v{i}"),
                &[angle.cos(), angle.sin(), 0.1, 0.0],
            )
            .unwrap();
        }

        // Delete the current entry point explicitly.
        let meta_before = idx.metadata(&kv).unwrap().unwrap();
        let ep_id = meta_before.entry_point.unwrap();
        let ep_doc = idx.get_doc_id(&kv, ep_id).unwrap();
        assert!(idx.delete_vector(&mut kv, &ep_doc).unwrap());
        assert!(!idx.delete_vector(&mut kv, &ep_doc).unwrap());

        let meta_after = idx.metadata(&kv).unwrap().unwrap();
        assert_eq!(meta_after.count, 39);
        assert_ne!(meta_after.entry_point, Some(ep_id));
        assert!(meta_after.entry_point.is_some());

        // Update v0 to point directly at [0, 0, 1, 0] and verify it becomes rank #1.
        idx.upsert_vector(&mut kv, "v0", &[0.0, 0.0, 1.0, 0.0])
            .unwrap();
        let hits = idx.search_vectors(&kv, &[0.0, 0.0, 1.0, 0.0], 1).unwrap();
        assert_eq!(hits[0].doc_id, "v0");
        assert!((hits[0].score - 1.0).abs() < 1e-5);

        // Delete every remaining doc and verify KV has zero leftover keys.
        for i in 0..40usize {
            idx.delete_vector(&mut kv, &format!("v{i}")).unwrap();
        }
        assert!(idx.metadata(&kv).unwrap().is_none());
        assert!(kv.is_empty(), "expected empty KV after deleting all vectors, got {} keys", kv.len());
    }

    #[test]
    fn zero_norm_vector_cosine_has_no_nan() {
        let mut kv = MemKv::new();
        let idx = test_vec_index(DistanceMetric::Cosine);
        idx.upsert_vector(&mut kv, "zero", &[0.0, 0.0, 0.0, 0.0])
            .unwrap();
        idx.upsert_vector(&mut kv, "unit", &[1.0, 0.0, 0.0, 0.0])
            .unwrap();

        let hits = idx.search_vectors(&kv, &[1.0, 0.0, 0.0, 0.0], 2).unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].doc_id, "unit");
        assert_eq!(hits[1].doc_id, "zero");
        assert!(hits[1].score.is_finite());
        assert!((hits[1].score - 0.0).abs() < 1e-6);
    }
}
