//! Owner-scoped knowledge corpus: documents, chunks, assets, search postings,
//! consent settings, and the visual-enrichment claim queue.
//!
//! Physical layout mirrors the legacy SQLite schema one-to-one so every legacy
//! query plan has an exact ordered equivalent:
//!
//! - `knowledge_document_documents` — versioned document metadata records
//!   (blob-spilling), keyed by length-prefixed document id. Asset counts are
//!   computed at read time like the legacy `_DOCUMENT_WITH_COUNTS` subqueries.
//! - `knowledge_chunk_documents` — versioned chunk records keyed by
//!   (document id, big-endian ordinal); each record retains its deduplicated
//!   casefolded term list so postings can be torn down exactly on delete.
//! - `knowledge_asset_documents` — versioned asset records keyed by
//!   length-prefixed asset id. The record denormalizes `document_id` (the
//!   legacy column) so owner-wide aggregates scan one namespace.
//! - `knowledge_asset_ordinals` — (document id, big-endian ordinal) → asset
//!   id, reproducing `ORDER BY ordinal` per-document asset reads.
//! - `knowledge_chunk_asset_links` — (document id, chunk ordinal, reference
//!   ordinal, asset id) → relation, reproducing the link table's
//!   `ORDER BY chunk_ordinal, ordinal, asset_id` scan order.
//! - `knowledge_asset_chunk_reverse` — (asset id, document id, chunk ordinal)
//!   reverse links for the enriched-chunk rewrite in `asset.update`.
//! - `knowledge_terms` — (term, document id, chunk ordinal) postings; the
//!   value repeats (document id, ordinal) so scans never parse keys.
//! - `knowledge_documents_by_sha256` — digest → creation-ordered
//!   (sequence, document id) list. Creation order matches legacy rowid order,
//!   so `find_digest` returns the same row SQLite's unspecified `fetch_one`
//!   deterministically returns. Duplicates are only reachable through
//!   `document.replace` (create dedupes by digest).
//! - `knowledge_settings` — owner consent row plus the document creation
//!   sequence counter.
//! - `knowledge_enrichment_queue` — derived claim queue keyed by
//!   (kind rank, created_at bits, document id, ordinal) so ascending scan
//!   order equals the legacy claim `ORDER BY`. Entries exist exactly for
//!   assets in the pending/running class.
//! - `knowledge_enrichment_owners` — TENANT-GLOBAL derived index: an entry
//!   exists exactly while the owner has visual enrichment enabled AND at
//!   least one pending/running asset on a library/shared document, which is
//!   precisely the legacy `enrichment.owners` predicate. Every mutation that
//!   can change that predicate delta-adjusts the entry; enabling visual
//!   enrichment re-establishes the count with one bounded scan.
//!
//! Legacy divergence notes (contract-sanctioned fail-closed posture):
//! - Scan bounds (`MAX_KNOWLEDGE_*`) reject with resource-exhausted where
//!   SQLite would grind through unbounded rows.
//! - Truthy non-scalar `query`/`category`/`sort`/`document_id` filter values
//!   (JSON arrays/objects) are rejected; legacy would stringify Python reprs.
//! - `document.create` reusing an existing id with a different digest is a
//!   typed conflict; legacy surfaces a raw SQLite integrity error.

mod indexes;
mod keys;
mod lifecycle;
mod ops;
mod records;
#[cfg(test)]
mod tests;

#[cfg(test)]
use indexes::encode_digest_index;
use indexes::{
    adjust_owner_index, asset_json, asset_projection_json, chunk_json, counts_by_document,
    decode_digest_index, decode_owner_index, digest_index_insert, digest_index_remove,
    document_asset_counts, encode_response, list_chunk_refs, list_document_assets,
    list_document_records, load_metadata, metadata_json, next_document_sequence, queue_delete,
    queue_insert, resync_owner_index, scan_owner_assets, scoped_document_ids, settings_json,
    AssetCounts,
};
pub(crate) use keys::python_strip;
use keys::{
    asset_entity_key, asset_raw, category_of, chunk_entity_key, conflict,
    document_chunk_logical_key, document_entity_key, document_raw, in_issue_class, in_queue_class,
    invalid_data, invalid_input, is_python_whitespace, is_scoped, link_raw, ordinal_raw,
    owner_index_entity_key, owner_key, parse_chunk_key, push_text, python_casefold, queue_raw,
    read_text, reverse_raw, scan_prefix, seconds, term_raw, ASSET_LOGICAL_NAMESPACE,
    CHUNK_LOGICAL_NAMESPACE, DOCUMENT_CATEGORIES, DOCUMENT_LOGICAL_NAMESPACE, DOCUMENT_SCOPES,
    DOCUMENT_SEQUENCE_KEY, DOCUMENT_SORTS, ENRICHMENT_STATUSES, MUTABLE_ASSET_FIELDS, SETTINGS_KEY,
};
use lifecycle::{cascade_delete_document, insert_document};
pub use ops::KnowledgeRequest;
#[cfg(test)]
use ops::{catalog_name_matches, document_create, enrichment_owners, settings_patch};
pub(crate) use ops::{execute, retain_turn_attachments};
pub use records::ValidatedDocument;
use records::{
    read_asset_record, read_chunk_record, read_document_record, read_settings, search_terms,
    sha256_digest, write_asset_record, write_chunk_record, write_document_record, write_settings,
    AssetRecord, ChunkRecord, DocumentRecord, SettingsRecord,
};
pub(crate) use records::{validate_document, ValidatedAssetRef};
