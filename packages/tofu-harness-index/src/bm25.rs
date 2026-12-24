//! Transactional KV-backed Okapi BM25 full-text inverted index.
//!
//! # Responsibility
//!
//! Stores corpus statistics, document metadata, exact document frequencies (`df`), and
//! fine-grained per-`(term, doc)` postings strictly inside ordered key-value pairs under
//! an [`IndexScope`] prefix.
//!
//! # Key Layout
//!
//! All keys share the scope prefix `<prefix>`:
//! - `<prefix>/meta` -> 16-byte LE [`CorpusStats`] (`doc_count: u64`, `total_tokens: u64`)
//! - `<prefix>/doc/<doc_id>` -> versioned binary [`DocMeta`] with O(1) header (`created_at_ms`, `token_len`, `namespace`, `metadata`, `terms`); legacy JSON [`DocMeta`] rows remain transparently readable
//! - `<prefix>/df/<term>` -> 8-byte LE `u64` (deleted when `df` reaches `0`)
//! - `<prefix>/post/<term>\0<doc_id>` -> 8-byte LE `(tf: u32, doc_token_len: u32)` (legacy 4-byte `tf`-only postings remain readable for backward compatibility)
//!
//! # Why One Key Per `(term, doc)` Posting?
//!
//! In a Copy-on-Write (COW) B+Tree, updating a monolithic posting list rewrites the entire
//! posting blob (and every page along its root-to-leaf path) on every single document insert.
//! Storing one small key per `(term, doc)` mutates ONLY that document's term entries,
//! minimizing COW page amplification while supporting O(1) branch forks and exact delta updates.
//!
//! # Scoring Formula
//!
//! Exact Okapi BM25 with protocol-standard constants `k1 = 1.2`, `b = 0.75` and
//! Robertson-Sparck Jones IDF:
//! `IDF(t) = ln(1 + (N - df(t) + 0.5) / (df(t) + 0.5))`

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::cache::HybridReadCache;
use crate::kv::{KvRead, KvWrite};
use crate::tokenizer::{for_each_token, tokenize_with_counts};
use crate::{validate_doc_id, IndexError, IndexScope};

/// Protocol-standard Okapi BM25 term-frequency saturation parameter.
pub const BM25_K1: f64 = 1.2;

/// Protocol-standard Okapi BM25 document-length normalization parameter.
pub const BM25_B: f64 = 0.75;

/// Self-describing v1 binary prefix magic for `<prefix>/doc/<doc_id>` records.
///
/// The leading NUL byte (`0x00`) cannot begin any valid JSON document, guaranteeing
/// unambiguous backward-compatible decoding of legacy JSON `DocMeta` rows on disk.
///
/// Layout:
/// - `[0..4]`   magic `[0x00, b'T', b'D', 0x01]`
/// - `[4..12]`  `created_at_ms: u64` (LE)
/// - `[12..16]` `token_len: u32` (LE)
/// - `[16..20]` `ns_len: u32` (LE)
/// - `[20..24]` `meta_json_len: u32` (LE)
/// - `[24..24+ns_len]` namespace UTF-8 bytes
/// - `[24+ns_len..24+ns_len+meta_json_len]` metadata JSON bytes
/// - `[24+ns_len+meta_json_len..]` `terms_count: u32` (LE) followed by `[term_len: u32 LE][utf8]`
const DOC_BIN_MAGIC: [u8; 4] = [0x00, b'T', b'D', 0x01];
const DOC_BIN_HEADER_LEN: usize = 24;

/// Corpus-wide statistics persisted at `<prefix>/meta`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CorpusStats {
    pub doc_count: u64,
    pub total_tokens: u64,
}

impl CorpusStats {
    fn encode(&self) -> Vec<u8> {
        let mut buf = Vec::with_capacity(16);
        buf.extend_from_slice(&self.doc_count.to_le_bytes());
        buf.extend_from_slice(&self.total_tokens.to_le_bytes());
        buf
    }

    pub(crate) fn decode(bytes: &[u8]) -> Result<Self, IndexError> {
        if bytes.len() != 16 {
            return Err(IndexError::Codec(format!(
                "expected 16 bytes for BM25 corpus stats, got {}",
                bytes.len()
            )));
        }
        let mut d = [0u8; 8];
        let mut t = [0u8; 8];
        d.copy_from_slice(&bytes[0..8]);
        t.copy_from_slice(&bytes[8..16]);
        Ok(Self {
            doc_count: u64::from_le_bytes(d),
            total_tokens: u64::from_le_bytes(t),
        })
    }
}

/// Per-document metadata persisted at `<prefix>/doc/<doc_id>`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DocMeta {
    pub doc_id: String,
    pub token_len: u32,
    /// Sorted list of unique indexed terms for O(|terms|) delete and update-diff.
    pub terms: Vec<String>,
    pub metadata: Value,
    pub created_at_ms: u64,
    pub namespace: String,
}

/// Search-facing projection of [`DocMeta`]: everything ranking, filtering,
/// and hit materialization needs except the retained term list / token count.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub(crate) struct LightDocMeta {
    pub metadata: Value,
    pub created_at_ms: u64,
    #[serde(default)]
    pub namespace: String,
}

/// Snapshot-loading header projection of [`DocMeta`]: skips deserializing
/// `terms: Vec<String>` when loading in-memory read cache snapshots.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub(crate) struct DocMetaHeader {
    pub doc_id: String,
    pub token_len: u32,
    pub metadata: Value,
    pub created_at_ms: u64,
    #[serde(default)]
    pub namespace: String,
}

#[derive(Deserialize)]
struct LegacyCreatedAtOnly {
    created_at_ms: u64,
}

/// Evaluates whether `metadata` satisfies `metadata_eq` predicates.
#[inline]
fn matches_metadata_eq(metadata_eq: &BTreeMap<String, Value>, metadata: &Value) -> bool {
    if metadata_eq.is_empty() {
        return true;
    }
    let Some(obj) = metadata.as_object() else {
        return false;
    };
    for (k, expected_val) in metadata_eq {
        if obj.get(k) != Some(expected_val) {
            return false;
        }
    }
    true
}

pub(crate) fn encode_doc_meta<'a, I>(
    doc_id: &str,
    token_len: u32,
    terms_count: usize,
    terms: I,
    metadata: &Value,
    created_at_ms: u64,
    namespace: &str,
) -> Result<Vec<u8>, IndexError>
where
    I: IntoIterator<Item = &'a str>,
{
    let ns_bytes = namespace.as_bytes();
    let ns_len = u32::try_from(ns_bytes.len())
        .map_err(|_| IndexError::Codec(format!("namespace too large for '{doc_id}'")))?;
    let meta_json: Cow<'_, [u8]> = if metadata.is_null() {
        Cow::Borrowed(b"null")
    } else {
        Cow::Owned(serde_json::to_vec(metadata).map_err(|e| {
            IndexError::Codec(format!(
                "failed to encode DocMeta metadata for '{doc_id}': {e}"
            ))
        })?)
    };
    let meta_json_len = u32::try_from(meta_json.len())
        .map_err(|_| IndexError::Codec(format!("metadata too large for '{doc_id}'")))?;
    let terms_count_u32 = u32::try_from(terms_count)
        .map_err(|_| IndexError::Codec(format!("term count too large for '{doc_id}'")))?;

    let mut buf = Vec::with_capacity(
        DOC_BIN_HEADER_LEN + ns_bytes.len() + meta_json.len() + 4 + terms_count.saturating_mul(12),
    );
    buf.extend_from_slice(&DOC_BIN_MAGIC);
    buf.extend_from_slice(&created_at_ms.to_le_bytes());
    buf.extend_from_slice(&token_len.to_le_bytes());
    buf.extend_from_slice(&ns_len.to_le_bytes());
    buf.extend_from_slice(&meta_json_len.to_le_bytes());
    buf.extend_from_slice(ns_bytes);
    buf.extend_from_slice(&meta_json);
    buf.extend_from_slice(&terms_count_u32.to_le_bytes());
    let mut written_terms = 0usize;
    for term in terms {
        let tb = term.as_bytes();
        let tlen = u32::try_from(tb.len())
            .map_err(|_| IndexError::Codec(format!("term too large for '{doc_id}'")))?;
        buf.extend_from_slice(&tlen.to_le_bytes());
        buf.extend_from_slice(tb);
        written_terms += 1;
    }
    debug_assert_eq!(written_terms, terms_count);
    Ok(buf)
}

#[inline]
fn parse_doc_bin_prefix<'a>(
    bytes: &'a [u8],
    doc_id: &str,
) -> Result<(u64, u32, &'a [u8], &'a [u8], &'a [u8]), IndexError> {
    if bytes.len() < DOC_BIN_HEADER_LEN {
        return Err(IndexError::Codec(format!(
            "truncated binary DocMeta header for '{doc_id}': {} bytes",
            bytes.len()
        )));
    }
    let created_at_ms = u64::from_le_bytes([
        bytes[4], bytes[5], bytes[6], bytes[7], bytes[8], bytes[9], bytes[10], bytes[11],
    ]);
    let token_len = u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]);
    let ns_len = u32::from_le_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]) as usize;
    let meta_json_len = u32::from_le_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]) as usize;

    let ns_end = DOC_BIN_HEADER_LEN.checked_add(ns_len).ok_or_else(|| {
        IndexError::Codec(format!("DocMeta namespace length overflow for '{doc_id}'"))
    })?;
    let meta_end = ns_end.checked_add(meta_json_len).ok_or_else(|| {
        IndexError::Codec(format!("DocMeta metadata length overflow for '{doc_id}'"))
    })?;
    if meta_end > bytes.len() {
        return Err(IndexError::Codec(format!(
            "truncated binary DocMeta payload for '{doc_id}': need {meta_end} bytes, got {}",
            bytes.len()
        )));
    }
    Ok((
        created_at_ms,
        token_len,
        &bytes[DOC_BIN_HEADER_LEN..ns_end],
        &bytes[ns_end..meta_end],
        &bytes[meta_end..],
    ))
}

#[inline]
fn decode_meta_json(meta_json: &[u8], doc_id: &str) -> Result<Value, IndexError> {
    if meta_json == b"null" {
        return Ok(Value::Null);
    }
    serde_json::from_slice(meta_json).map_err(|e| {
        IndexError::Codec(format!(
            "failed to decode DocMeta metadata for '{doc_id}': {e}"
        ))
    })
}

fn decode_doc_meta(doc_id: &str, bytes: &[u8]) -> Result<DocMeta, IndexError> {
    if bytes.starts_with(&DOC_BIN_MAGIC) {
        let (created_at_ms, token_len, ns_bytes, meta_json, terms_tail) =
            parse_doc_bin_prefix(bytes, doc_id)?;
        let namespace = std::str::from_utf8(ns_bytes)
            .map_err(|e| {
                IndexError::Codec(format!("non-UTF8 DocMeta namespace for '{doc_id}': {e}"))
            })?
            .to_owned();
        let metadata = decode_meta_json(meta_json, doc_id)?;
        if terms_tail.len() < 4 {
            return Err(IndexError::Codec(format!(
                "truncated binary DocMeta terms count for '{doc_id}'"
            )));
        }
        let terms_count =
            u32::from_le_bytes([terms_tail[0], terms_tail[1], terms_tail[2], terms_tail[3]])
                as usize;
        let mut cursor = 4usize;
        let mut terms = Vec::with_capacity(terms_count.min(terms_tail.len() / 4));
        for _ in 0..terms_count {
            let len_end = cursor.checked_add(4).ok_or_else(|| {
                IndexError::Codec(format!("DocMeta term length overflow for '{doc_id}'"))
            })?;
            if len_end > terms_tail.len() {
                return Err(IndexError::Codec(format!(
                    "truncated binary DocMeta term length for '{doc_id}'"
                )));
            }
            let tlen = u32::from_le_bytes([
                terms_tail[cursor],
                terms_tail[cursor + 1],
                terms_tail[cursor + 2],
                terms_tail[cursor + 3],
            ]) as usize;
            let term_end = len_end.checked_add(tlen).ok_or_else(|| {
                IndexError::Codec(format!("DocMeta term bytes overflow for '{doc_id}'"))
            })?;
            if term_end > terms_tail.len() {
                return Err(IndexError::Codec(format!(
                    "truncated binary DocMeta term payload for '{doc_id}'"
                )));
            }
            let term = std::str::from_utf8(&terms_tail[len_end..term_end])
                .map_err(|e| {
                    IndexError::Codec(format!("non-UTF8 DocMeta term for '{doc_id}': {e}"))
                })?
                .to_owned();
            terms.push(term);
            cursor = term_end;
        }
        if cursor != terms_tail.len() {
            return Err(IndexError::Codec(format!(
                "trailing bytes in binary DocMeta for '{doc_id}'"
            )));
        }
        return Ok(DocMeta {
            doc_id: doc_id.to_owned(),
            token_len,
            terms,
            metadata,
            created_at_ms,
            namespace,
        });
    }
    serde_json::from_slice(bytes)
        .map_err(|e| IndexError::Codec(format!("failed to decode DocMeta for '{doc_id}': {e}")))
}

fn decode_doc_light(doc_id: &str, bytes: &[u8]) -> Result<LightDocMeta, IndexError> {
    if bytes.starts_with(&DOC_BIN_MAGIC) {
        let (created_at_ms, _token_len, ns_bytes, meta_json, _terms_tail) =
            parse_doc_bin_prefix(bytes, doc_id)?;
        let namespace = std::str::from_utf8(ns_bytes)
            .map_err(|e| {
                IndexError::Codec(format!("non-UTF8 DocMeta namespace for '{doc_id}': {e}"))
            })?
            .to_owned();
        let metadata = decode_meta_json(meta_json, doc_id)?;
        return Ok(LightDocMeta {
            metadata,
            created_at_ms,
            namespace,
        });
    }
    serde_json::from_slice(bytes)
        .map_err(|e| IndexError::Codec(format!("failed to decode DocMeta for '{doc_id}': {e}")))
}

/// Decodes a [`DocMetaHeader`] from either the v1 binary layout (zero `terms` scanning)
/// or legacy JSON rows on disk. Used by [`crate::cache::HybridReadCache`] snapshot loading.
pub(crate) fn decode_doc_meta_header(
    doc_id: &str,
    bytes: &[u8],
) -> Result<DocMetaHeader, IndexError> {
    if bytes.starts_with(&DOC_BIN_MAGIC) {
        let (created_at_ms, token_len, ns_bytes, meta_json, _terms_tail) =
            parse_doc_bin_prefix(bytes, doc_id)?;
        let namespace = std::str::from_utf8(ns_bytes)
            .map_err(|e| {
                IndexError::Codec(format!("non-UTF8 DocMeta namespace for '{doc_id}': {e}"))
            })?
            .to_owned();
        let metadata = decode_meta_json(meta_json, doc_id)?;
        return Ok(DocMetaHeader {
            doc_id: doc_id.to_owned(),
            token_len,
            metadata,
            created_at_ms,
            namespace,
        });
    }
    serde_json::from_slice(bytes)
        .map_err(|e| IndexError::Codec(format!("failed to decode DocMeta for '{doc_id}': {e}")))
}

/// O(1) zero-allocation extraction of `created_at_ms` from binary `DocMeta` headers,
/// falling back cleanly to JSON decode for legacy rows.
#[inline]
fn decode_doc_created_at_ms(doc_id: &str, bytes: &[u8]) -> Result<u64, IndexError> {
    if bytes.starts_with(&DOC_BIN_MAGIC) {
        let (created_at_ms, _, _, _, _) = parse_doc_bin_prefix(bytes, doc_id)?;
        return Ok(created_at_ms);
    }
    let parsed: LegacyCreatedAtOnly = serde_json::from_slice(bytes)
        .map_err(|e| IndexError::Codec(format!("failed to decode DocMeta for '{doc_id}': {e}")))?;
    Ok(parsed.created_at_ms)
}

/// O(1) zero-allocation filter + timestamp check against binary `DocMeta` headers
/// (decoding `metadata` JSON ONLY when `filter.metadata_eq` is non-empty AND namespace matched),
/// falling back transparently to legacy JSON rows.
#[inline]
fn decode_doc_filter_and_created_at(
    doc_id: &str,
    bytes: &[u8],
    filter: &SearchFilter,
) -> Result<(bool, u64), IndexError> {
    if bytes.starts_with(&DOC_BIN_MAGIC) {
        let (created_at_ms, _, ns_bytes, meta_json, _) = parse_doc_bin_prefix(bytes, doc_id)?;
        if let Some(expected_ns) = &filter.namespace {
            if ns_bytes != expected_ns.as_bytes() {
                return Ok((false, created_at_ms));
            }
        }
        if filter.metadata_eq.is_empty() {
            return Ok((true, created_at_ms));
        }
        if meta_json == b"null" {
            return Ok((false, created_at_ms));
        }
        let metadata = decode_meta_json(meta_json, doc_id)?;
        return Ok((
            matches_metadata_eq(&filter.metadata_eq, &metadata),
            created_at_ms,
        ));
    }
    let doc: LightDocMeta = serde_json::from_slice(bytes)
        .map_err(|e| IndexError::Codec(format!("failed to decode DocMeta for '{doc_id}': {e}")))?;
    Ok((
        filter.matches(&doc.namespace, &doc.metadata),
        doc.created_at_ms,
    ))
}

/// Exact structured filter applied to candidate documents during search.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SearchFilter {
    /// Optional exact namespace match.
    pub namespace: Option<String>,
    /// Required exact key-value matches against top-level fields of `DocMeta::metadata`.
    pub metadata_eq: BTreeMap<String, Value>,
}

impl SearchFilter {
    /// Returns `true` if no filter predicates are active.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.namespace.is_none() && self.metadata_eq.is_empty()
    }

    /// Evaluates whether a document with the given `namespace` and `metadata` satisfies this filter.
    pub fn matches(&self, namespace: &str, metadata: &Value) -> bool {
        if let Some(expected_ns) = &self.namespace {
            if namespace != expected_ns {
                return false;
            }
        }
        if !self.metadata_eq.is_empty() {
            let Some(obj) = metadata.as_object() else {
                return false;
            };
            for (k, expected_val) in &self.metadata_eq {
                if obj.get(k) != Some(expected_val) {
                    return false;
                }
            }
        }
        true
    }
}

/// Ranked BM25 full-text search hit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SearchHit {
    pub doc_id: String,
    pub score: f64,
    pub matched_terms: Vec<String>,
    pub metadata: Value,
    pub namespace: String,
    pub created_at_ms: u64,
}

/// Stateless handle to a KV-backed Okapi BM25 full-text index scoped to an [`IndexScope`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bm25Index {
    scope: IndexScope,
}

impl Bm25Index {
    /// Creates a handle targeting the given isolated [`IndexScope`].
    pub fn new(scope: IndexScope) -> Self {
        Self { scope }
    }

    /// Returns the index's key-prefix scope.
    #[inline]
    pub fn scope(&self) -> &IndexScope {
        &self.scope
    }

    #[inline]
    pub(crate) fn meta_key(&self) -> Vec<u8> {
        self.scope.join_key(b"meta")
    }

    #[inline]
    pub(crate) fn doc_prefix(&self) -> Vec<u8> {
        self.scope.join_key(b"doc/")
    }

    #[inline]
    fn doc_key(&self, doc_id: &str) -> Vec<u8> {
        self.scope.join_key2(b"doc/", doc_id.as_bytes())
    }

    #[inline]
    pub(crate) fn df_prefix(&self) -> Vec<u8> {
        self.scope.join_key(b"df/")
    }

    #[inline]
    fn df_key(&self, term: &str) -> Vec<u8> {
        self.scope.join_key2(b"df/", term.as_bytes())
    }

    #[inline]
    pub(crate) fn post_all_prefix(&self) -> Vec<u8> {
        self.scope.join_key(b"post/")
    }

    #[inline]
    fn post_key(&self, term: &str, doc_id: &str) -> Vec<u8> {
        let prefix = self.scope.as_bytes();
        let mut out = Vec::with_capacity(prefix.len() + 1 + 5 + term.len() + 1 + doc_id.len());
        out.extend_from_slice(prefix);
        out.push(b'/');
        out.extend_from_slice(b"post/");
        out.extend_from_slice(term.as_bytes());
        out.push(0);
        out.extend_from_slice(doc_id.as_bytes());
        out
    }

    /// Reads the current [`CorpusStats`] (`{ doc_count: 0, total_tokens: 0 }` if uninitialized).
    pub fn corpus_stats<K: KvRead + ?Sized>(&self, kv: &K) -> Result<CorpusStats, IndexError> {
        let mut stats = CorpusStats::default();
        kv.get_with(&self.meta_key(), &mut |bytes| {
            stats = CorpusStats::decode(bytes)?;
            Ok(())
        })?;
        Ok(stats)
    }

    /// Reads the persisted [`DocMeta`] for `doc_id`, if present.
    pub fn get_document<K: KvRead + ?Sized>(
        &self,
        kv: &K,
        doc_id: &str,
    ) -> Result<Option<DocMeta>, IndexError> {
        validate_doc_id(doc_id)?;
        let mut out = None;
        kv.get_with(&self.doc_key(doc_id), &mut |bytes| {
            out = Some(decode_doc_meta(doc_id, bytes)?);
            Ok(())
        })?;
        Ok(out)
    }

    /// Reads only the search-facing projection of [`DocMeta`] (namespace,
    /// metadata, creation time), skipping retention of the full term list.
    /// Used by search/filter/scoring paths that never need `terms` or
    /// `token_len` beyond what postings already carry.
    pub(crate) fn get_document_light_scratch<K: KvRead + ?Sized>(
        &self,
        kv: &K,
        key_buf: &mut Vec<u8>,
        prefix_len: usize,
        doc_id: &str,
    ) -> Result<Option<LightDocMeta>, IndexError> {
        key_buf.truncate(prefix_len);
        key_buf.extend_from_slice(doc_id.as_bytes());
        let mut out = None;
        kv.get_with(key_buf, &mut |bytes| {
            out = Some(decode_doc_light(doc_id, bytes)?);
            Ok(())
        })?;
        Ok(out)
    }

    /// Reads ONLY `created_at_ms` in O(1) without allocating or parsing JSON on binary rows.
    pub(crate) fn get_document_created_at_ms_scratch<K: KvRead + ?Sized>(
        &self,
        kv: &K,
        key_buf: &mut Vec<u8>,
        prefix_len: usize,
        doc_id: &str,
    ) -> Result<Option<u64>, IndexError> {
        key_buf.truncate(prefix_len);
        key_buf.extend_from_slice(doc_id.as_bytes());
        let mut out = None;
        kv.get_with(key_buf, &mut |bytes| {
            out = Some(decode_doc_created_at_ms(doc_id, bytes)?);
            Ok(())
        })?;
        Ok(out)
    }

    /// Evaluates `filter` and reads `created_at_ms` without decoding `terms` (and with zero
    /// allocations / zero JSON parsing when `filter.metadata_eq` is empty or namespace rejects).
    pub(crate) fn check_document_filter_scratch<K: KvRead + ?Sized>(
        &self,
        kv: &K,
        key_buf: &mut Vec<u8>,
        prefix_len: usize,
        doc_id: &str,
        filter: &SearchFilter,
    ) -> Result<Option<(bool, u64)>, IndexError> {
        key_buf.truncate(prefix_len);
        key_buf.extend_from_slice(doc_id.as_bytes());
        let mut out = None;
        kv.get_with(key_buf, &mut |bytes| {
            out = Some(decode_doc_filter_and_created_at(doc_id, bytes, filter)?);
            Ok(())
        })?;
        Ok(out)
    }

    /// Reads the exact document frequency (`df`) for `term` (`0` if absent).
    pub fn document_frequency<K: KvRead + ?Sized>(
        &self,
        kv: &K,
        term: &str,
    ) -> Result<u64, IndexError> {
        let mut df = 0u64;
        kv.get_with(&self.df_key(term), &mut |bytes| {
            df = decode_u64_le(bytes, "df")?;
            Ok(())
        })?;
        Ok(df)
    }

    /// Inserts or replaces a document in the default (empty) namespace.
    pub fn upsert_document<K: KvWrite + ?Sized>(
        &self,
        kv: &mut K,
        doc_id: &str,
        text: &str,
        metadata: Value,
        created_at_ms: u64,
    ) -> Result<(), IndexError> {
        self.upsert_document_with_namespace(kv, doc_id, text, "", metadata, created_at_ms)
    }

    /// Inserts or replaces a document in `namespace`, keeping `df` and `CorpusStats` exact.
    ///
    /// When replacing an existing `doc_id`, only changed/removed/added term postings are
    /// mutated in KV — unchanged terms keep their existing `df` without redundant writes.
    pub fn upsert_document_with_namespace<K: KvWrite + ?Sized>(
        &self,
        kv: &mut K,
        doc_id: &str,
        text: &str,
        namespace: &str,
        metadata: Value,
        created_at_ms: u64,
    ) -> Result<(), IndexError> {
        validate_doc_id(doc_id)?;
        self.upsert_document_with_namespace_validated(
            kv,
            doc_id,
            text,
            namespace,
            metadata,
            created_at_ms,
        )
    }

    pub(crate) fn upsert_document_with_namespace_validated<K: KvWrite + ?Sized>(
        &self,
        kv: &mut K,
        doc_id: &str,
        text: &str,
        namespace: &str,
        metadata: Value,
        created_at_ms: u64,
    ) -> Result<(), IndexError> {
        let (new_token_len, new_counts) = tokenize_with_counts(text);
        let mut stats = self.corpus_stats(kv)?;
        let existing = self.get_document(kv, doc_id)?;

        match existing {
            None => {
                for (term, &tf) in &new_counts {
                    kv.put(
                        self.post_key(term, doc_id),
                        encode_posting(tf, new_token_len),
                    )?;
                    self.adjust_df(kv, term, 1)?;
                }
                stats.doc_count = stats.doc_count.checked_add(1).ok_or_else(|| {
                    IndexError::Codec("BM25 corpus doc_count overflow".to_string())
                })?;
                stats.total_tokens = stats
                    .total_tokens
                    .checked_add(u64::from(new_token_len))
                    .ok_or_else(|| {
                        IndexError::Codec("BM25 corpus total_tokens overflow".to_string())
                    })?;
            }
            Some(old_doc) => {
                let old_terms: BTreeSet<&str> = old_doc.terms.iter().map(String::as_str).collect();

                // Remove postings & decrement df for terms no longer present in the document.
                for &old_term in &old_terms {
                    if !new_counts.contains_key(old_term) {
                        kv.delete(&self.post_key(old_term, doc_id))?;
                        self.adjust_df(kv, old_term, -1)?;
                    }
                }

                // Write postings for all current terms; only increment df for newly introduced terms.
                for (term, &tf) in &new_counts {
                    kv.put(
                        self.post_key(term, doc_id),
                        encode_posting(tf, new_token_len),
                    )?;
                    if !old_terms.contains(term.as_str()) {
                        self.adjust_df(kv, term, 1)?;
                    }
                }

                stats.total_tokens = stats
                    .total_tokens
                    .saturating_sub(u64::from(old_doc.token_len))
                    .checked_add(u64::from(new_token_len))
                    .ok_or_else(|| {
                        IndexError::Codec("BM25 corpus total_tokens overflow".to_string())
                    })?;
            }
        }

        let encoded_doc = encode_doc_meta(
            doc_id,
            new_token_len,
            new_counts.len(),
            new_counts.keys().map(String::as_str),
            &metadata,
            created_at_ms,
            namespace,
        )?;
        kv.put(self.doc_key(doc_id), encoded_doc)?;
        kv.put(self.meta_key(), stats.encode())?;
        Ok(())
    }

    /// Batch-upserts pre-validated documents, accumulating `df` deltas and `CorpusStats`
    /// in memory across the entire batch and flushing dirty `df` / `meta` entries ONCE
    /// at batch end. Produces bit-for-bit identical KV entries to sequential upserts.
    pub(crate) fn upsert_documents_batch_validated<K: KvWrite + ?Sized>(
        &self,
        kv: &mut K,
        docs: &[crate::hybrid::HybridDoc],
    ) -> Result<(), IndexError> {
        if docs.is_empty() {
            return Ok(());
        }

        let mut stats = self.corpus_stats(kv)?;
        let initial_empty = stats.doc_count == 0;
        let mut df_deltas: HashMap<String, i64> = HashMap::new();
        let mut seen_in_batch: HashSet<&str> = if initial_empty {
            HashSet::with_capacity(docs.len())
        } else {
            HashSet::new()
        };

        for doc in docs {
            let doc_id = doc.id.as_str();
            let (new_token_len, new_counts) = tokenize_with_counts(&doc.text);
            let existing = if initial_empty && seen_in_batch.insert(doc_id) {
                None
            } else {
                self.get_document(kv, doc_id)?
            };

            match existing {
                None => {
                    for (term, &tf) in &new_counts {
                        kv.put(
                            self.post_key(term, doc_id),
                            encode_posting(tf, new_token_len),
                        )?;
                        if let Some(d) = df_deltas.get_mut(term.as_str()) {
                            *d += 1;
                        } else {
                            df_deltas.insert(term.clone(), 1);
                        }
                    }
                    stats.doc_count = stats.doc_count.checked_add(1).ok_or_else(|| {
                        IndexError::Codec("BM25 corpus doc_count overflow".to_string())
                    })?;
                    stats.total_tokens = stats
                        .total_tokens
                        .checked_add(u64::from(new_token_len))
                        .ok_or_else(|| {
                        IndexError::Codec("BM25 corpus total_tokens overflow".to_string())
                    })?;
                }
                Some(old_doc) => {
                    let old_terms: BTreeSet<&str> =
                        old_doc.terms.iter().map(String::as_str).collect();

                    for &old_term in &old_terms {
                        if !new_counts.contains_key(old_term) {
                            kv.delete(&self.post_key(old_term, doc_id))?;
                            if let Some(d) = df_deltas.get_mut(old_term) {
                                *d -= 1;
                            } else {
                                df_deltas.insert(old_term.to_owned(), -1);
                            }
                        }
                    }

                    for (term, &tf) in &new_counts {
                        kv.put(
                            self.post_key(term, doc_id),
                            encode_posting(tf, new_token_len),
                        )?;
                        if !old_terms.contains(term.as_str()) {
                            if let Some(d) = df_deltas.get_mut(term.as_str()) {
                                *d += 1;
                            } else {
                                df_deltas.insert(term.clone(), 1);
                            }
                        }
                    }

                    stats.total_tokens = stats
                        .total_tokens
                        .saturating_sub(u64::from(old_doc.token_len))
                        .checked_add(u64::from(new_token_len))
                        .ok_or_else(|| {
                            IndexError::Codec("BM25 corpus total_tokens overflow".to_string())
                        })?;
                }
            }

            let encoded_doc = encode_doc_meta(
                doc_id,
                new_token_len,
                new_counts.len(),
                new_counts.keys().map(String::as_str),
                &doc.metadata,
                doc.created_at_ms,
                &doc.namespace,
            )?;
            kv.put(self.doc_key(doc_id), encoded_doc)?;
        }

        // Flush accumulated `df` deltas once per unique touched term.
        if initial_empty {
            for (term, delta) in df_deltas {
                if delta > 0 {
                    kv.put(self.df_key(&term), (delta as u64).to_le_bytes().to_vec())?;
                }
            }
        } else {
            for (term, delta) in df_deltas {
                if delta != 0 {
                    self.adjust_df(kv, &term, delta)?;
                }
            }
        }
        kv.put(self.meta_key(), stats.encode())?;
        Ok(())
    }

    /// Deletes a document and cleans up every associated posting, `df` entry, and `CorpusStats`.
    ///
    /// Returns `Ok(true)` if the document existed and was removed, or `Ok(false)` if absent.
    pub fn delete_document<K: KvWrite + ?Sized>(
        &self,
        kv: &mut K,
        doc_id: &str,
    ) -> Result<bool, IndexError> {
        validate_doc_id(doc_id)?;
        let Some(old_doc) = self.get_document(kv, doc_id)? else {
            return Ok(false);
        };

        for term in &old_doc.terms {
            kv.delete(&self.post_key(term, doc_id))?;
            self.adjust_df(kv, term, -1)?;
        }
        kv.delete(&self.doc_key(doc_id))?;

        let mut stats = self.corpus_stats(kv)?;
        stats.doc_count = stats.doc_count.saturating_sub(1);
        stats.total_tokens = stats
            .total_tokens
            .saturating_sub(u64::from(old_doc.token_len));
        if stats.doc_count == 0 {
            kv.delete(&self.meta_key())?;
        } else {
            kv.put(self.meta_key(), stats.encode())?;
        }

        Ok(true)
    }

    /// Executes an exact Okapi BM25 search accelerated by a COW-root-keyed [`HybridReadCache`].
    ///
    /// Produces 100% bit-for-bit identical results to [`Self::search_bm25`], while serving warm
    /// snapshots directly out of contiguous in-memory inverted postings with zero KV reads.
    pub fn search_bm25_cached<K: KvRead + ?Sized>(
        &self,
        kv: &K,
        cache: &HybridReadCache,
        root_fingerprint: [u8; 32],
        query: &str,
        filter: &SearchFilter,
        limit: usize,
    ) -> Result<Vec<SearchHit>, IndexError> {
        cache.search_bm25(self, kv, root_fingerprint, query, filter, limit)
    }

    /// Executes Phase-1 exact Okapi BM25 scoring WITHOUT materializing `DocMeta` JSON payloads
    /// for 8-byte postings. Used by [`crate::HybridIndex::search`] on unfiltered queries to
    /// defer `DocMeta` fetches until after RRF truncation to `query.limit`.
    pub(crate) fn search_bm25_deferred<K: KvRead + ?Sized>(
        &self,
        kv: &K,
        query: &str,
        limit: usize,
    ) -> Result<Vec<DeferredBm25Hit>, IndexError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let (query_terms, scored) = self.score_bm25_candidates(kv, query, limit)?;
        let mut out = Vec::with_capacity(scored.len());
        for cand in scored {
            let matched_terms =
                materialize_matched_terms(&query_terms, cand.term_mask, cand.extra_terms);
            out.push(DeferredBm25Hit {
                doc_id: cand.doc_id,
                score: cand.score,
                matched_terms,
                loaded_doc: cand.loaded_doc,
            });
        }
        Ok(out)
    }

    /// Executes Phase-1 exact Okapi BM25 scoring with an active [`SearchFilter`], deferring
    /// full `LightDocMeta` materialization until after RRF truncation in [`crate::HybridIndex::search`].
    /// Reports only IDs actually rejected by the filter. Unexamined candidates beyond
    /// the limit may still match during vector retrieval.
    pub(crate) fn search_bm25_filtered_deferred<K: KvRead + ?Sized>(
        &self,
        kv: &K,
        query: &str,
        filter: &SearchFilter,
        limit: usize,
        mut on_rejected: impl FnMut(String),
    ) -> Result<Vec<DeferredFilteredBm25Hit>, IndexError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let (query_terms, scored) = self.score_bm25_candidates(kv, query, usize::MAX)?;
        if scored.is_empty() {
            return Ok(Vec::new());
        }
        let mut doc_key_buf = self.doc_prefix();
        let doc_prefix_len = doc_key_buf.len();
        let mut out = Vec::with_capacity(limit.min(scored.len()));
        for cand in scored {
            let (matched, created_at_ms, loaded_doc) = match cand.loaded_doc {
                Some(d) => {
                    let ok = filter.matches(&d.namespace, &d.metadata);
                    let ts = d.created_at_ms;
                    (ok, ts, Some(d))
                }
                None => match self.check_document_filter_scratch(
                    kv,
                    &mut doc_key_buf,
                    doc_prefix_len,
                    &cand.doc_id,
                    filter,
                )? {
                    Some((ok, ts)) => (ok, ts, None),
                    None => {
                        return Err(IndexError::Codec(format!(
                            "dangling posting references missing DocMeta '{}'",
                            cand.doc_id
                        )));
                    }
                },
            };
            if !matched {
                on_rejected(cand.doc_id);
                continue;
            }
            let matched_terms =
                materialize_matched_terms(&query_terms, cand.term_mask, cand.extra_terms);
            out.push(DeferredFilteredBm25Hit {
                doc_id: cand.doc_id,
                score: cand.score,
                matched_terms,
                created_at_ms,
                loaded_doc,
            });
            if out.len() >= limit {
                break;
            }
        }
        Ok(out)
    }

    /// Executes an exact Okapi BM25 search with optional namespace/metadata filtering.
    ///
    /// Results are ordered descending by BM25 score, breaking ties deterministically by
    /// ascending `doc_id`.
    pub fn search_bm25<K: KvRead + ?Sized>(
        &self,
        kv: &K,
        query: &str,
        filter: &SearchFilter,
        limit: usize,
    ) -> Result<Vec<SearchHit>, IndexError> {
        if limit == 0 {
            return Ok(Vec::new());
        }

        // With an empty filter every ranked candidate becomes a hit, so
        // the ranking may stop at `limit`; a filtering search must rank the
        // full candidate set because rejected hits do not consume the limit.
        let has_filter = !filter.is_empty();
        let rank_cap = if has_filter { usize::MAX } else { limit };
        let (query_terms, scored) = self.score_bm25_candidates(kv, query, rank_cap)?;
        if scored.is_empty() {
            return Ok(Vec::new());
        }

        // Phase 2: Evaluate `SearchFilter` in descending score order using the O(1) binary
        // header (zero JSON/terms decode for rejected docs) and materialize `LightDocMeta`
        // only for accepted hits, stopping immediately once `limit` hits are collected!
        let mut doc_key_buf = self.doc_prefix();
        let doc_prefix_len = doc_key_buf.len();
        let mut hits = Vec::with_capacity(limit.min(scored.len()));
        for cand in scored {
            let (namespace, metadata, created_at_ms) = match cand.loaded_doc {
                Some(d) => {
                    if has_filter && !filter.matches(&d.namespace, &d.metadata) {
                        continue;
                    }
                    (d.namespace, d.metadata, d.created_at_ms)
                }
                None => {
                    doc_key_buf.truncate(doc_prefix_len);
                    doc_key_buf.extend_from_slice(cand.doc_id.as_bytes());
                    let mut matched_doc: Option<Option<LightDocMeta>> = None;
                    kv.get_with(&doc_key_buf, &mut |bytes| {
                        if has_filter {
                            let (ok, _) =
                                decode_doc_filter_and_created_at(&cand.doc_id, bytes, filter)?;
                            if !ok {
                                matched_doc = Some(None);
                                return Ok(());
                            }
                        }
                        matched_doc = Some(Some(decode_doc_light(&cand.doc_id, bytes)?));
                        Ok(())
                    })?;
                    match matched_doc {
                        Some(Some(d)) => (d.namespace, d.metadata, d.created_at_ms),
                        Some(None) => continue,
                        None => {
                            return Err(IndexError::Codec(format!(
                                "dangling posting references missing DocMeta '{}'",
                                cand.doc_id
                            )));
                        }
                    }
                }
            };
            let matched_terms =
                materialize_matched_terms(&query_terms, cand.term_mask, cand.extra_terms);
            hits.push(SearchHit {
                doc_id: cand.doc_id,
                score: cand.score,
                matched_terms,
                metadata,
                namespace,
                created_at_ms,
            });
            if hits.len() >= limit {
                break;
            }
        }

        Ok(hits)
    }

    fn score_bm25_candidates<K: KvRead + ?Sized>(
        &self,
        kv: &K,
        query: &str,
        limit: usize,
    ) -> Result<(Vec<String>, Vec<ScoredCandidate>), IndexError> {
        let query_terms = unique_query_terms(query);
        if query_terms.is_empty() {
            return Ok((query_terms, Vec::new()));
        }

        let stats = self.corpus_stats(kv)?;
        if stats.doc_count == 0 {
            return Ok((query_terms, Vec::new()));
        }

        let n = stats.doc_count as f64;
        let avgdl = if stats.total_tokens == 0 {
            1.0
        } else {
            stats.total_tokens as f64 / n
        };
        let use_bitmask = query_terms.len() <= 64;

        struct CandidateAccum {
            token_len: u32,
            length_norm: f64,
            score: f64,
            term_mask: u64,
            extra_terms: Vec<usize>,
            // Only legacy postings need metadata during scoring. Keep the
            // payload out of the common path's hash table and ranking vector.
            loaded_doc: Option<Box<LightDocMeta>>,
        }

        let mut candidates: HashMap<String, CandidateAccum> = HashMap::new();
        let mut pending_legacy = Vec::new();

        // Reusable key buffers to avoid per-term heap allocations.
        let mut df_buf = self.df_prefix();
        let df_base_len = df_buf.len();
        let mut post_buf = self.post_all_prefix();
        let post_base_len = post_buf.len();

        for (term_idx, term) in query_terms.iter().enumerate() {
            df_buf.truncate(df_base_len);
            df_buf.extend_from_slice(term.as_bytes());
            let mut df = 0u64;
            kv.get_with(&df_buf, &mut |bytes| {
                df = decode_u64_le(bytes, "df")?;
                Ok(())
            })?;
            if df == 0 {
                continue;
            }
            let df_f = df as f64;
            let ratio = ((n - df_f + 0.5) / (df_f + 0.5)).max(0.0);
            let idf = (1.0 + ratio).ln();
            let bit = if use_bitmask { 1u64 << term_idx } else { 0 };

            let add_term = |entry: &mut CandidateAccum, tf: u32| {
                if entry.token_len > 0 {
                    let tf_f = f64::from(tf);
                    entry.score += idf * (tf_f * (BM25_K1 + 1.0)) / (tf_f + entry.length_norm);
                    if use_bitmask {
                        entry.term_mask |= bit;
                    } else {
                        entry.extra_terms.push(term_idx);
                    }
                }
            };
            let first_posting = |token_len: u32, tf, loaded_doc| {
                let dl = f64::from(token_len);
                let mut entry = CandidateAccum {
                    token_len,
                    length_norm: BM25_K1 * (1.0 - BM25_B + BM25_B * (dl / avgdl)),
                    score: 0.0,
                    term_mask: 0,
                    extra_terms: Vec::new(),
                    loaded_doc,
                };
                add_term(&mut entry, tf);
                entry
            };

            post_buf.truncate(post_base_len);
            post_buf.extend_from_slice(term.as_bytes());
            post_buf.push(0);
            let prefix_len = post_buf.len();
            kv.scan_prefix_each(&post_buf, &mut |key, val| {
                let doc_id_bytes = &key[prefix_len..];
                let doc_id = std::str::from_utf8(doc_id_bytes).map_err(|e| {
                    IndexError::Codec(format!("non-UTF8 doc_id in posting key: {e}"))
                })?;
                let (tf, doc_len_opt) = decode_posting(val)?;
                if tf == 0 {
                    return Ok(());
                }

                // Borrowed lookup first: multi-term queries hit the same candidate
                // repeatedly, avoiding owned `String` allocation and accumulating
                // exact BM25 score inline in canonical `term_idx` order with zero
                // per-candidate `Vec` allocation for queries <= 64 unique terms.
                if let Some(entry) = candidates.get_mut(doc_id) {
                    add_term(entry, tf);
                } else if let Some(token_len) = doc_len_opt {
                    candidates.insert(doc_id.to_owned(), first_posting(token_len, tf, None));
                } else {
                    pending_legacy.push((doc_id.to_owned(), tf));
                }
                Ok(())
            })?;

            // Streaming visitors may hold the transaction exclusively. Resolve
            // missing lengths after this scan, before accumulating the next term.
            for (doc_id, tf) in pending_legacy.drain(..) {
                let Some(doc) = self.get_document(kv, &doc_id)? else {
                    return Err(IndexError::Codec(format!(
                        "dangling posting references missing DocMeta '{doc_id}'"
                    )));
                };
                // Validate the full record as before, but release its term list now.
                let loaded_doc = Box::new(LightDocMeta {
                    namespace: doc.namespace,
                    metadata: doc.metadata,
                    created_at_ms: doc.created_at_ms,
                });
                candidates.insert(doc_id, first_posting(doc.token_len, tf, Some(loaded_doc)));
            }
        }
        drop(pending_legacy);

        if candidates.is_empty() {
            return Ok((query_terms, Vec::new()));
        }

        let mut scored: Vec<ScoredCandidate> = Vec::with_capacity(candidates.len());
        for (doc_id, acc) in candidates {
            if acc.score > 0.0 {
                scored.push(ScoredCandidate {
                    doc_id,
                    score: acc.score,
                    term_mask: acc.term_mask,
                    extra_terms: acc.extra_terms,
                    loaded_doc: acc.loaded_doc,
                });
            }
        }

        // Rank by descending score, ties by ascending doc_id (a total order:
        // doc_ids are unique). When the caller capped the ranking, select
        // the top `limit` with `select_nth_unstable` and sort only those;
        // the retained set is identical to full-sort-then-truncate.
        let by_rank = |a: &ScoredCandidate, b: &ScoredCandidate| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| a.doc_id.cmp(&b.doc_id))
        };
        if limit > 0 && scored.len() > limit {
            scored.select_nth_unstable_by(limit - 1, by_rank);
            scored.truncate(limit);
        }
        scored.sort_by(by_rank);

        Ok((query_terms, scored))
    }

    fn adjust_df<K: KvWrite + ?Sized>(
        &self,
        kv: &mut K,
        term: &str,
        delta: i64,
    ) -> Result<(), IndexError> {
        let key = self.df_key(term);
        let mut current = 0u64;
        kv.get_with(&key, &mut |bytes| {
            current = decode_u64_le(bytes, "df")?;
            Ok(())
        })?;
        let next = if delta >= 0 {
            current
                .checked_add(delta as u64)
                .ok_or_else(|| IndexError::Codec(format!("df overflow for term '{term}'")))?
        } else {
            current.saturating_sub(delta.unsigned_abs())
        };
        if next == 0 {
            kv.delete(&key)?;
        } else {
            kv.put(key, next.to_le_bytes().to_vec())?;
        }
        Ok(())
    }
}

pub(crate) struct DeferredBm25Hit {
    pub(crate) doc_id: String,
    pub(crate) score: f64,
    pub(crate) matched_terms: Vec<String>,
    pub(crate) loaded_doc: Option<Box<LightDocMeta>>,
}

pub(crate) struct DeferredFilteredBm25Hit {
    pub(crate) doc_id: String,
    pub(crate) score: f64,
    pub(crate) matched_terms: Vec<String>,
    pub(crate) created_at_ms: u64,
    pub(crate) loaded_doc: Option<Box<LightDocMeta>>,
}

struct ScoredCandidate {
    doc_id: String,
    score: f64,
    term_mask: u64,
    extra_terms: Vec<usize>,
    loaded_doc: Option<Box<LightDocMeta>>,
}

fn materialize_matched_terms(
    query_terms: &[String],
    mut term_mask: u64,
    extra_terms: Vec<usize>,
) -> Vec<String> {
    if !extra_terms.is_empty() {
        return extra_terms
            .into_iter()
            .map(|idx| query_terms[idx].clone())
            .collect();
    }
    let mut matched = Vec::with_capacity(term_mask.count_ones() as usize);
    while term_mask != 0 {
        let idx = term_mask.trailing_zeros() as usize;
        matched.push(query_terms[idx].clone());
        term_mask &= term_mask - 1;
    }
    matched
}

pub(crate) fn unique_query_terms(query: &str) -> Vec<String> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut terms = Vec::new();
    for_each_token(query, &mut |token| {
        if !seen.contains(token) {
            let owned = token.to_owned();
            seen.insert(owned.clone());
            terms.push(owned);
        }
    });
    terms
}

pub(crate) fn decode_u64_le(bytes: &[u8], label: &str) -> Result<u64, IndexError> {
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

fn encode_posting(tf: u32, doc_token_len: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(8);
    out.extend_from_slice(&tf.to_le_bytes());
    out.extend_from_slice(&doc_token_len.to_le_bytes());
    out
}

pub(crate) fn decode_posting(bytes: &[u8]) -> Result<(u32, Option<u32>), IndexError> {
    if bytes.len() == 8 {
        let tf = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        let dl = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        Ok((tf, Some(dl)))
    } else if bytes.len() == 4 {
        let tf = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        Ok((tf, None))
    } else {
        Err(IndexError::Codec(format!(
            "expected 4 or 8 bytes for posting value, got {}",
            bytes.len()
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kv::MemKv;
    use serde_json::json;

    fn test_index() -> Bm25Index {
        Bm25Index::new(IndexScope::for_tenant("acme", "memories").unwrap())
    }

    #[test]
    fn exact_okapi_bm25_ranking_english_cjk_and_code() {
        let mut kv = MemKv::new();
        let idx = test_index();

        idx.upsert_document(
            &mut kv,
            "doc_code_exact",
            "Refactored parseHttpResponse and snake_case_router in src/bm25.rs",
            json!({"kind": "code"}),
            1000,
        )
        .unwrap();
        idx.upsert_document(
            &mut kv,
            "doc_code_partial",
            "General http response handler with router utilities",
            json!({"kind": "code"}),
            1001,
        )
        .unwrap();
        idx.upsert_document(
            &mut kv,
            "doc_cjk",
            "在纯Rust中实现事务性COW向量数据库与BM25全文检索索引",
            json!({"lang": "zh"}),
            1002,
        )
        .unwrap();
        idx.upsert_document(
            &mut kv,
            "doc_cjk_noise",
            "今天的天气很好，数据库备份完成了",
            json!({"lang": "zh"}),
            1003,
        )
        .unwrap();

        // Exact camelCase symbol query ranks exact symbol match strictly above partial match.
        let hits = idx
            .search_bm25(&kv, "parseHttpResponse", &SearchFilter::default(), 10)
            .unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].doc_id, "doc_code_exact");
        assert!(hits[0].score > hits[1].score);
        assert!(hits[0]
            .matched_terms
            .contains(&"parsehttpresponse".to_string()));

        // CJK compound query ranks rich match above partial overlap.
        let cjk_hits = idx
            .search_bm25(&kv, "向量数据库索引", &SearchFilter::default(), 10)
            .unwrap();
        assert!(!cjk_hits.is_empty());
        assert_eq!(cjk_hits[0].doc_id, "doc_cjk");
        assert!(cjk_hits[0].score > cjk_hits[1].score);

        // Term prefix boundary safety: "cat" postings must never bleed into "catalog".
        idx.upsert_document(&mut kv, "d_cat", "cat", json!({}), 1004)
            .unwrap();
        idx.upsert_document(&mut kv, "d_catalog", "catalog", json!({}), 1005)
            .unwrap();
        let cat_hits = idx
            .search_bm25(&kv, "cat", &SearchFilter::default(), 10)
            .unwrap();
        assert_eq!(cat_hits.len(), 1);
        assert_eq!(cat_hits[0].doc_id, "d_cat");
    }

    #[test]
    fn upsert_replace_and_delete_preserve_exact_df_and_leave_zero_orphans() {
        let mut kv = MemKv::new();
        let idx = test_index();

        idx.upsert_document(&mut kv, "d1", "alpha beta gamma", json!({}), 10)
            .unwrap();
        idx.upsert_document(&mut kv, "d2", "beta delta", json!({}), 20)
            .unwrap();

        assert_eq!(
            idx.corpus_stats(&kv).unwrap(),
            CorpusStats {
                doc_count: 2,
                total_tokens: 5
            }
        );
        assert_eq!(idx.document_frequency(&kv, "alpha").unwrap(), 1);
        assert_eq!(idx.document_frequency(&kv, "beta").unwrap(), 2);
        assert_eq!(idx.document_frequency(&kv, "gamma").unwrap(), 1);
        assert_eq!(idx.document_frequency(&kv, "delta").unwrap(), 1);

        // Replace d1: drop alpha & gamma, keep beta (now repeated), add epsilon.
        idx.upsert_document(&mut kv, "d1", "beta beta epsilon", json!({"v": 2}), 30)
            .unwrap();

        assert_eq!(
            idx.corpus_stats(&kv).unwrap(),
            CorpusStats {
                doc_count: 2,
                total_tokens: 5
            }
        );
        assert_eq!(idx.document_frequency(&kv, "alpha").unwrap(), 0);
        assert_eq!(idx.document_frequency(&kv, "gamma").unwrap(), 0);
        assert_eq!(idx.document_frequency(&kv, "beta").unwrap(), 2);
        assert_eq!(idx.document_frequency(&kv, "epsilon").unwrap(), 1);
        assert!(idx
            .search_bm25(&kv, "alpha", &SearchFilter::default(), 10)
            .unwrap()
            .is_empty());

        // Delete both docs -> KV must be completely empty (zero leaked keys!).
        assert!(idx.delete_document(&mut kv, "d1").unwrap());
        assert!(!idx.delete_document(&mut kv, "d1").unwrap());
        assert!(idx.delete_document(&mut kv, "d2").unwrap());

        assert_eq!(idx.corpus_stats(&kv).unwrap(), CorpusStats::default());
        assert!(
            kv.is_empty(),
            "expected zero lingering KV keys after deleting all docs, got {}",
            kv.len()
        );
    }

    #[test]
    fn metadata_and_namespace_filtering() {
        let mut kv = MemKv::new();
        let idx = test_index();

        idx.upsert_document_with_namespace(
            &mut kv,
            "a",
            "database transaction checkpoint",
            "session-1",
            json!({"role": "assistant", "pinned": true}),
            1,
        )
        .unwrap();
        idx.upsert_document_with_namespace(
            &mut kv,
            "b",
            "database transaction checkpoint",
            "session-2",
            json!({"role": "assistant", "pinned": false}),
            2,
        )
        .unwrap();

        let mut filter = SearchFilter {
            namespace: Some("session-1".to_string()),
            metadata_eq: BTreeMap::new(),
        };
        filter.metadata_eq.insert("pinned".to_string(), json!(true));

        let hits = idx
            .search_bm25(&kv, "database checkpoint", &filter, 10)
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].doc_id, "a");
    }

    #[test]
    fn corrupt_kv_payload_returns_error_without_panicking() {
        let mut kv = MemKv::new();
        let idx = test_index();
        kv.put(idx.meta_key(), vec![1, 2, 3]).unwrap();
        let err = idx.corpus_stats(&kv).unwrap_err();
        assert!(matches!(err, IndexError::Codec(_)));

        // Truncated/corrupted binary DocMeta rows return IndexError::Codec cleanly.
        let mut bad_header = DOC_BIN_MAGIC.to_vec();
        bad_header.extend_from_slice(&[0u8; 8]);
        kv.put(idx.doc_key("trunc"), bad_header).unwrap();
        assert!(matches!(
            idx.get_document(&kv, "trunc"),
            Err(IndexError::Codec(_))
        ));
        assert!(matches!(
            decode_doc_created_at_ms("trunc", &kv.get(&idx.doc_key("trunc")).unwrap().unwrap()),
            Err(IndexError::Codec(_))
        ));

        // Corrupt term count beyond tail length.
        let mut bad_terms =
            encode_doc_meta("bad_terms", 2, 1, ["alpha"], &json!({"k": 1}), 1234, "ns").unwrap();
        bad_terms.pop();
        kv.put(idx.doc_key("bad_terms"), bad_terms).unwrap();
        assert!(matches!(
            idx.get_document(&kv, "bad_terms"),
            Err(IndexError::Codec(_))
        ));
    }

    #[test]
    fn legacy_json_doc_meta_and_v1_binary_doc_meta_are_transparently_interoperable() {
        let mut kv = MemKv::new();
        let idx = test_index();

        // Insert two documents using the current v1 binary header encoding.
        idx.upsert_document_with_namespace(
            &mut kv,
            "legacy_doc",
            "transactional checkpoint recovery",
            "session-a",
            json!({"tier": "core"}),
            10_000,
        )
        .unwrap();
        idx.upsert_document_with_namespace(
            &mut kv,
            "binary_doc",
            "transactional checkpoint recovery",
            "session-a",
            json!({"tier": "core"}),
            20_000,
        )
        .unwrap();

        // Verify v1 binary magic prefix on disk.
        let raw_bin = kv.get(&idx.doc_key("binary_doc")).unwrap().unwrap();
        assert!(raw_bin.starts_with(&DOC_BIN_MAGIC));

        // Overwrite `legacy_doc` directly with pre-v1 legacy JSON bytes (starting with `{`).
        let legacy_meta = idx.get_document(&kv, "legacy_doc").unwrap().unwrap();
        let legacy_json = serde_json::to_vec(&legacy_meta).unwrap();
        assert_eq!(legacy_json[0], b'{');
        kv.put(idx.doc_key("legacy_doc"), legacy_json).unwrap();

        // All read paths (full DocMeta, LightDocMeta, O(1) created_at_ms, filter check,
        // uncached BM25 search, and cached HybridReadCache snapshot) read both formats identically!
        assert_eq!(
            idx.get_document(&kv, "legacy_doc").unwrap(),
            Some(legacy_meta)
        );
        let mut key_buf = idx.doc_prefix();
        let prefix_len = key_buf.len();
        assert_eq!(
            idx.get_document_created_at_ms_scratch(&kv, &mut key_buf, prefix_len, "legacy_doc")
                .unwrap(),
            Some(10_000)
        );
        assert_eq!(
            idx.get_document_created_at_ms_scratch(&kv, &mut key_buf, prefix_len, "binary_doc")
                .unwrap(),
            Some(20_000)
        );

        let mut filter = SearchFilter {
            namespace: Some("session-a".to_string()),
            metadata_eq: BTreeMap::new(),
        };
        filter.metadata_eq.insert("tier".to_string(), json!("core"));

        let uncached = idx
            .search_bm25(&kv, "checkpoint recovery", &filter, 10)
            .unwrap();
        assert_eq!(uncached.len(), 2);

        let cache = HybridReadCache::new();
        let cached = idx
            .search_bm25_cached(
                &kv,
                &cache,
                kv.root_fingerprint(),
                "checkpoint recovery",
                &filter,
                10,
            )
            .unwrap();
        assert_eq!(cached, uncached);
    }
}
