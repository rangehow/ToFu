use super::{
    adjust_owner_index, asset_json, asset_projection_json, asset_raw, cascade_delete_document,
    category_of, chunk_json, conflict, counts_by_document, decode_digest_index, decode_owner_index,
    document_asset_counts, document_chunk_logical_key, document_raw, encode_response,
    in_issue_class, in_queue_class, insert_document, invalid_data, invalid_input, is_scoped,
    list_chunk_refs, list_document_assets, list_document_records, load_metadata, metadata_json,
    next_document_sequence, owner_index_entity_key, owner_key, parse_chunk_key, push_text,
    python_casefold, queue_delete, queue_insert, read_asset_record, read_chunk_record,
    read_document_record, read_settings, read_text, resync_owner_index, scan_owner_assets,
    scan_prefix, scoped_document_ids, search_terms, seconds, settings_json, sha256_digest,
    term_raw, write_asset_record, write_chunk_record, write_document_record, write_settings,
    AssetCounts, AssetRecord, ChunkRecord, DocumentRecord, SettingsRecord, ValidatedDocument,
    CHUNK_LOGICAL_NAMESPACE, DOCUMENT_CATEGORIES, DOCUMENT_SCOPES, DOCUMENT_SEQUENCE_KEY,
    DOCUMENT_SORTS, ENRICHMENT_STATUSES, MUTABLE_ASSET_FIELDS, SETTINGS_KEY,
};
use crate::authority::AuthorityDatabase;
use crate::authority::AuthorityTransaction;
use crate::entity::EntityKey;
use crate::generated_tofudb_ir::KNOWLEDGE_ASSET_CHUNK_REVERSE_NAMESPACE;
use crate::generated_tofudb_ir::KNOWLEDGE_ASSET_ORDINAL_INDEX_NAMESPACE;
use crate::generated_tofudb_ir::KNOWLEDGE_CHUNK_DOCUMENT_NAMESPACE;
use crate::generated_tofudb_ir::KNOWLEDGE_DIGEST_INDEX_NAMESPACE;
use crate::generated_tofudb_ir::KNOWLEDGE_ENRICHMENT_OWNER_INDEX_NAMESPACE;
use crate::generated_tofudb_ir::KNOWLEDGE_ENRICHMENT_QUEUE_NAMESPACE;
use crate::generated_tofudb_ir::KNOWLEDGE_SETTINGS_NAMESPACE;
use crate::generated_tofudb_ir::KNOWLEDGE_TERM_NAMESPACE;
use crate::generated_tofudb_ir::MAX_KNOWLEDGE_ASSETS_PER_DOCUMENT;
use crate::generated_tofudb_ir::MAX_KNOWLEDGE_ASSET_ID_CHARACTERS;
use crate::generated_tofudb_ir::MAX_KNOWLEDGE_ASSET_TEXT_CHARACTERS;
use crate::generated_tofudb_ir::MAX_KNOWLEDGE_CATALOG_PAGE_SIZE;
use crate::generated_tofudb_ir::MAX_KNOWLEDGE_CATALOG_QUERY_CHARACTERS;
use crate::generated_tofudb_ir::MAX_KNOWLEDGE_CHUNKS_PER_DOCUMENT;
use crate::generated_tofudb_ir::MAX_KNOWLEDGE_CHUNK_DOCUMENT_BYTES;
use crate::generated_tofudb_ir::MAX_KNOWLEDGE_CLAIM_SCAN_ROWS;
use crate::generated_tofudb_ir::MAX_KNOWLEDGE_DOCUMENT_ID_CHARACTERS;
use crate::generated_tofudb_ir::MAX_KNOWLEDGE_ENRICHMENT_ERROR_CHARACTERS;
use crate::generated_tofudb_ir::MAX_KNOWLEDGE_ENRICHMENT_OWNER_ROWS;
use crate::generated_tofudb_ir::MAX_KNOWLEDGE_MEDIA_METADATA_CHARACTERS;
use crate::generated_tofudb_ir::MAX_KNOWLEDGE_PAGE_ROWS;
use crate::generated_tofudb_ir::MAX_KNOWLEDGE_SEARCH_POSTINGS_SCAN;
use crate::generated_tofudb_ir::MAX_KNOWLEDGE_SEARCH_TOKENS;
use crate::generated_tofudb_ir::MAX_KNOWLEDGE_TERM_CHARACTERS;
use crate::generated_tofudb_ir::MAX_LEGACY_DOCUMENT_BYTES;
use crate::versioned_document;
use serde_json::json;
use serde_json::Value;
use std::collections::HashMap;
use std::collections::HashSet;
use std::io;

// ---------------------------------------------------------------------------
// Request surface.
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub enum KnowledgeRequest {
    DocumentList,
    DocumentGet {
        document_id: String,
    },
    DocumentMetadata {
        document_id: String,
    },
    DocumentAssets {
        document_id: String,
        offset: u64,
        limit: u64,
    },
    DocumentContent {
        document_id: String,
        offset: u64,
        limit: u64,
    },
    DocumentPatch {
        document_id: String,
        expected_scope_and_digest: Option<(String, String)>,
        scope: Option<String>,
        media_metadata_json: Option<String>,
        now_unix_ms: u64,
    },
    DocumentFindDigest {
        sha256: String,
    },
    DocumentCreate {
        document: ValidatedDocument,
        now_unix_ms: u64,
    },
    DocumentReplace {
        document: ValidatedDocument,
        expected_updated_at: Option<f64>,
        now_unix_ms: u64,
    },
    DocumentDelete {
        document_id: String,
        expected_scope: Option<String>,
        now_unix_ms: u64,
    },
    SettingsGet,
    SettingsPatch {
        enabled: Option<bool>,
        visual_enrichment: Option<bool>,
        now_unix_ms: u64,
    },
    Availability,
    AssetGet {
        asset_id: String,
    },
    EnrichmentActivity,
    EnrichmentOwners {
        limit: u64,
        after_user_id: u64,
    },
    AssetClaim {
        now_unix_ms: u64,
    },
    AssetUpdate {
        asset_id: String,
        updates: Vec<(String, String)>,
        expected_claim_updated_at: Option<f64>,
        chunk_content: Option<Value>,
        chunk_search_text: Option<Value>,
        now_unix_ms: u64,
    },
    AssetsMarkNoVision {
        now_unix_ms: u64,
    },
    Catalog {
        page: u64,
        page_size: u64,
        query: String,
        category: String,
        sort: String,
    },
    SearchCandidates {
        tokens: Vec<String>,
        document_id: String,
        limit: u64,
        query: Option<String>,
        embedding: Option<Vec<f32>>,
    },
    OwnerClear,
}

fn valid_document_id(document_id: &str) -> bool {
    !document_id.is_empty() && document_id.chars().count() <= MAX_KNOWLEDGE_DOCUMENT_ID_CHARACTERS
}

fn valid_asset_id(asset_id: &str) -> bool {
    !asset_id.is_empty() && asset_id.chars().count() <= MAX_KNOWLEDGE_ASSET_ID_CHARACTERS
}

fn valid_window(offset: u64, limit: u64) -> bool {
    (1..=MAX_KNOWLEDGE_PAGE_ROWS as u64).contains(&limit) && offset <= u32::MAX as u64
}

impl KnowledgeRequest {
    pub fn mutates_state(&self) -> bool {
        matches!(
            self,
            Self::DocumentCreate { .. }
                | Self::DocumentReplace { .. }
                | Self::DocumentDelete { .. }
                | Self::DocumentPatch { .. }
                | Self::SettingsPatch { .. }
                | Self::AssetClaim { .. }
                | Self::AssetUpdate { .. }
                | Self::AssetsMarkNoVision { .. }
                | Self::OwnerClear
        )
    }

    pub fn validate(&self) -> io::Result<usize> {
        let literal_bytes = match self {
            Self::DocumentList
            | Self::SettingsGet
            | Self::Availability
            | Self::EnrichmentActivity
            | Self::OwnerClear => 0,
            Self::DocumentGet { document_id } | Self::DocumentMetadata { document_id } => {
                if !valid_document_id(document_id) {
                    return Err(invalid_input("invalid knowledge document identity"));
                }
                document_id.len()
            }
            Self::DocumentDelete {
                document_id,
                expected_scope,
                ..
            } => {
                if !valid_document_id(document_id)
                    || expected_scope
                        .as_deref()
                        .is_some_and(|scope| !DOCUMENT_SCOPES.contains(&scope))
                {
                    return Err(invalid_input("invalid knowledge document delete condition"));
                }
                document_id.len() + expected_scope.as_ref().map_or(0, String::len)
            }
            Self::DocumentAssets {
                document_id,
                offset,
                limit,
            }
            | Self::DocumentContent {
                document_id,
                offset,
                limit,
            } => {
                if !valid_document_id(document_id) || !valid_window(*offset, *limit) {
                    return Err(invalid_input("invalid knowledge document window"));
                }
                document_id.len() + 16
            }
            Self::DocumentPatch {
                document_id,
                expected_scope_and_digest,
                scope,
                media_metadata_json,
                now_unix_ms,
            } => {
                let scope_valid = scope
                    .as_deref()
                    .is_none_or(|scope| DOCUMENT_SCOPES.contains(&scope));
                let metadata_valid = media_metadata_json.as_deref().is_none_or(|metadata| {
                    metadata.chars().count() <= MAX_KNOWLEDGE_MEDIA_METADATA_CHARACTERS
                        && serde_json::from_str::<Value>(metadata)
                            .is_ok_and(|decoded| decoded.is_object())
                });
                if !valid_document_id(document_id)
                    || expected_scope_and_digest
                        .as_ref()
                        .is_some_and(|(expected, digest)| {
                            !DOCUMENT_SCOPES.contains(&expected.as_str())
                                || sha256_digest(digest.clone()).is_err()
                        })
                    || !scope_valid
                    || !metadata_valid
                    || (scope.is_none() && media_metadata_json.is_none())
                    || *now_unix_ms == 0
                {
                    return Err(invalid_input("invalid knowledge document patch"));
                }
                document_id.len()
                    + expected_scope_and_digest
                        .as_ref()
                        .map_or(0, |(scope, digest)| scope.len() + digest.len())
                    + scope.as_deref().map_or(0, str::len)
                    + media_metadata_json.as_deref().map_or(0, str::len)
            }
            Self::DocumentFindDigest { sha256 } => {
                if sha256.len() != 64
                    || !sha256
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
                {
                    return Err(invalid_input("invalid knowledge document sha256"));
                }
                64
            }
            Self::DocumentCreate { document, .. } | Self::DocumentReplace { document, .. } => {
                if !document.invariants_hold() {
                    return Err(invalid_input("invalid knowledge document payload"));
                }
                document.id.len() + document.sha256.len() + 256
            }
            Self::SettingsPatch { now_unix_ms, .. } => {
                // An empty patch is a legacy-sanctioned no-op upsert.
                if *now_unix_ms == 0 {
                    return Err(invalid_input("invalid knowledge settings patch"));
                }
                2
            }
            Self::AssetGet { asset_id } => {
                if !valid_asset_id(asset_id) {
                    return Err(invalid_input("invalid knowledge asset identity"));
                }
                asset_id.len()
            }
            Self::EnrichmentOwners {
                limit,
                after_user_id,
            } => {
                if !(1..=MAX_KNOWLEDGE_ENRICHMENT_OWNER_ROWS as u64).contains(limit)
                    || *after_user_id > i64::MAX as u64
                {
                    return Err(invalid_input("invalid knowledge enrichment owner limit"));
                }
                16
            }
            Self::AssetClaim { now_unix_ms } | Self::AssetsMarkNoVision { now_unix_ms } => {
                if *now_unix_ms == 0 {
                    return Err(invalid_input("invalid knowledge enrichment mutation"));
                }
                0
            }
            Self::AssetUpdate {
                asset_id,
                updates,
                expected_claim_updated_at,
                chunk_content,
                chunk_search_text,
                now_unix_ms,
            } => {
                if !valid_asset_id(asset_id)
                    || updates.is_empty()
                    || *now_unix_ms == 0
                    || expected_claim_updated_at
                        .is_some_and(|value| !value.is_finite() || value <= 0.0)
                {
                    return Err(invalid_input("invalid knowledge asset update"));
                }
                let mut bytes = asset_id.len();
                for (field, value) in updates {
                    let maximum = if matches!(field.as_str(), "description" | "ocr_text") {
                        MAX_KNOWLEDGE_ASSET_TEXT_CHARACTERS
                    } else {
                        MAX_KNOWLEDGE_ENRICHMENT_ERROR_CHARACTERS
                    };
                    if !MUTABLE_ASSET_FIELDS.contains(&field.as_str())
                        || value.chars().count() > maximum
                        || (field == "enrichment_status"
                            && !ENRICHMENT_STATUSES.contains(&value.as_str()))
                    {
                        return Err(invalid_input("invalid knowledge asset update field"));
                    }
                    bytes = bytes
                        .checked_add(field.len() + value.len())
                        .ok_or_else(|| {
                            crate::resource_exhaustion::accounting_overflow(
                                "knowledge update byte overflow",
                            )
                        })?;
                }
                for optional in [chunk_content, chunk_search_text].into_iter().flatten() {
                    match optional {
                        Value::Null => {}
                        Value::String(text) => {
                            bytes = bytes.checked_add(text.len()).ok_or_else(|| {
                                crate::resource_exhaustion::accounting_overflow(
                                    "knowledge update byte overflow",
                                )
                            })?;
                        }
                        _ => {}
                    }
                }
                bytes
            }
            Self::Catalog {
                page,
                page_size,
                query,
                category,
                sort,
            } => {
                if *page == 0
                    || !(1..=MAX_KNOWLEDGE_CATALOG_PAGE_SIZE as u64).contains(page_size)
                    || query.chars().count() > MAX_KNOWLEDGE_CATALOG_QUERY_CHARACTERS
                    || !DOCUMENT_CATEGORIES.contains(&category.as_str())
                    || !DOCUMENT_SORTS.contains(&sort.as_str())
                {
                    return Err(invalid_input("invalid knowledge catalogue filter"));
                }
                query.len() + category.len() + sort.len() + 24
            }
            Self::SearchCandidates {
                tokens,
                document_id,
                limit,
                query,
                embedding,
            } => {
                let has_query = query.as_deref().is_some_and(|q| !q.trim().is_empty());
                let has_embedding = embedding.as_ref().is_some_and(|e| !e.is_empty());
                if (tokens.is_empty() && !has_query && !has_embedding)
                    || tokens.len() > MAX_KNOWLEDGE_SEARCH_TOKENS
                    || !(1..=MAX_KNOWLEDGE_PAGE_ROWS as u64).contains(limit)
                    || document_id.chars().count() > MAX_KNOWLEDGE_DOCUMENT_ID_CHARACTERS
                {
                    return Err(invalid_input("invalid knowledge search request"));
                }
                let mut bytes = document_id.len() + 16;
                for token in tokens {
                    if token.is_empty() || token.chars().count() > MAX_KNOWLEDGE_TERM_CHARACTERS {
                        return Err(invalid_input("invalid knowledge search token"));
                    }
                    bytes = bytes.checked_add(token.len()).ok_or_else(|| {
                        crate::resource_exhaustion::accounting_overflow(
                            "knowledge search byte overflow",
                        )
                    })?;
                }
                if let Some(q) = query {
                    if q.chars().count() > 4096 {
                        return Err(invalid_input("invalid knowledge search query"));
                    }
                    bytes = bytes.checked_add(q.len()).ok_or_else(|| {
                        crate::resource_exhaustion::accounting_overflow(
                            "knowledge search byte overflow",
                        )
                    })?;
                }
                if let Some(emb) = embedding {
                    if emb.len() > 8192 || !emb.iter().all(|v| v.is_finite()) {
                        return Err(invalid_input("invalid knowledge search embedding"));
                    }
                    bytes = bytes
                        .checked_add(emb.len().saturating_mul(4))
                        .ok_or_else(|| {
                            crate::resource_exhaustion::accounting_overflow(
                                "knowledge search byte overflow",
                            )
                        })?;
                }
                bytes
            }
        };
        if literal_bytes > MAX_LEGACY_DOCUMENT_BYTES {
            return Err(crate::resource_exhaustion::domain_bound(
                "knowledge request exceeds the IR literal budget",
            ));
        }
        Ok(literal_bytes)
    }
}

// ---------------------------------------------------------------------------
// Operation implementations.
// ---------------------------------------------------------------------------

fn document_list(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
) -> io::Result<Vec<u8>> {
    let records = list_document_records(database, transaction)?;
    let owner_assets = scan_owner_assets(database, transaction)?;
    let counts = counts_by_document(&owner_assets);
    let mut scoped: Vec<&DocumentRecord> = records
        .iter()
        .filter(|record| is_scoped(&record.scope))
        .collect();
    scoped.sort_by(|left, right| {
        right
            .created_at
            .partial_cmp(&left.created_at)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| right.id.cmp(&left.id))
    });
    let empty = AssetCounts {
        total: 0,
        pending: 0,
        issues: 0,
    };
    let rows = scoped
        .into_iter()
        .map(|record| metadata_json(record, counts.get(&record.id).unwrap_or(&empty)))
        .collect::<Vec<_>>();
    encode_response(&Value::Array(rows))
}

fn document_get(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    document_id: &str,
) -> io::Result<Option<Vec<u8>>> {
    let Some(record) = read_document_record(database, transaction, document_id)? else {
        return Ok(None);
    };
    let counts = document_asset_counts(database, transaction, document_id)?;
    let assets = list_document_assets(database, transaction, document_id)?;
    let chunk_prefix = document_raw(document_id)?;
    let chunk_rows = scan_prefix(
        database,
        transaction,
        KNOWLEDGE_CHUNK_DOCUMENT_NAMESPACE,
        &chunk_prefix,
        MAX_KNOWLEDGE_CHUNKS_PER_DOCUMENT,
    )?;
    let mut chunks = Vec::with_capacity(chunk_rows.len());
    for (chunk_key, _) in chunk_rows {
        let (chunk_document_id, chunk_ordinal) = parse_chunk_key(chunk_key.key_bytes())?;
        let Some(raw) = versioned_document::get_value_with_blob_owner_bounded(
            database,
            transaction,
            &chunk_key,
            CHUNK_LOGICAL_NAMESPACE,
            &document_chunk_logical_key(&chunk_document_id, chunk_ordinal),
            transaction.owner_user_id(),
            MAX_KNOWLEDGE_CHUNK_DOCUMENT_BYTES,
        )?
        else {
            return Err(invalid_data("knowledge chunk row is missing"));
        };
        let chunk: ChunkRecord = serde_json::from_slice(&raw)
            .map_err(|_| invalid_data("knowledge chunk record is malformed"))?;
        let refs = list_chunk_refs(database, transaction, document_id, chunk.ordinal)?;
        chunks.push(chunk_json(&chunk, &refs));
    }
    let mut document = metadata_json(&record, &counts);
    let object = document
        .as_object_mut()
        .ok_or_else(|| invalid_data("knowledge document projection is malformed"))?;
    object.insert("chunks".to_owned(), Value::Array(chunks));
    object.insert(
        "assets".to_owned(),
        Value::Array(assets.iter().map(asset_json).collect()),
    );
    encode_response(&document).map(Some)
}

fn document_metadata(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    document_id: &str,
) -> io::Result<Option<Vec<u8>>> {
    load_metadata(database, transaction, document_id)?
        .map(|metadata| encode_response(&metadata))
        .transpose()
}

fn document_assets(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    document_id: &str,
    offset: u64,
    limit: u64,
) -> io::Result<Option<Vec<u8>>> {
    if read_document_record(database, transaction, document_id)?.is_none() {
        return Ok(None);
    }
    let prefix = document_raw(document_id)?;
    let rows = scan_prefix(
        database,
        transaction,
        KNOWLEDGE_ASSET_ORDINAL_INDEX_NAMESPACE,
        &prefix,
        MAX_KNOWLEDGE_ASSETS_PER_DOCUMENT,
    )?;
    let mut assets = Vec::new();
    for (_, asset_id) in rows
        .iter()
        .skip(usize::try_from(offset).unwrap_or(usize::MAX))
        .take(limit as usize)
    {
        let asset_id = String::from_utf8(asset_id.clone())
            .map_err(|_| invalid_data("knowledge asset ordinal index is not UTF-8"))?;
        let record = read_asset_record(database, transaction, &asset_id)?.ok_or_else(|| {
            invalid_data("knowledge asset ordinal index references a missing asset")
        })?;
        assets.push(asset_json(&record));
    }
    encode_response(&Value::Array(assets)).map(Some)
}

fn document_content(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    document_id: &str,
    offset: u64,
    limit: u64,
) -> io::Result<Option<Vec<u8>>> {
    let Some(record) = read_document_record(database, transaction, document_id)? else {
        return Ok(None);
    };
    let counts = document_asset_counts(database, transaction, document_id)?;
    let mut chunks = Vec::new();
    if offset <= u32::MAX as u64 {
        let upper = offset.saturating_add(limit).min(u32::MAX as u64 + 1);
        for ordinal in offset..upper {
            let Some(chunk) = read_chunk_record(database, transaction, document_id, ordinal)?
            else {
                // Legacy range-selects ordinals >= offset; a gap simply
                // contributes no row. Validated documents are contiguous, so
                // the first gap ends the page.
                break;
            };
            let refs = list_chunk_refs(database, transaction, document_id, ordinal)?;
            chunks.push(chunk_json(&chunk, &refs));
            if chunks.len() as u64 >= limit {
                break;
            }
        }
    }
    let total = record.chunk_count;
    let response = json!({
        "document": metadata_json(&record, &counts),
        "chunks": chunks,
        "pagination": {
            "offset": offset,
            "limit": limit,
            "total_items": total,
            "has_more": offset + chunks_len(&chunks) < total,
        },
    });
    encode_response(&response).map(Some)
}

fn chunks_len(chunks: &[Value]) -> u64 {
    chunks.len() as u64
}

fn document_patch(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    document_id: &str,
    scope: Option<&str>,
    expected_scope_and_digest: Option<(&str, &str)>,
    media_metadata_json: Option<&str>,
    now_unix_ms: u64,
) -> io::Result<Option<Vec<u8>>> {
    let Some(mut record) = read_document_record(database, transaction, document_id)? else {
        return Ok(None);
    };
    if let Some((expected_scope, digest)) = expected_scope_and_digest {
        if record.sha256 != digest
            || (record.scope != expected_scope && scope != Some(record.scope.as_str()))
        {
            return Err(crate::semantic_executor::conflict_fence(
                "Knowledge document changed before sharing",
            ));
        }
        if scope == Some(record.scope.as_str()) {
            return document_metadata(database, transaction, document_id);
        }
    }
    let now = seconds(now_unix_ms);
    let mut assets = list_document_assets(database, transaction, document_id)?;
    let contribution_before = contribution(&record.scope, &assets);

    let old_scope = record.scope.clone();
    if let Some(scope) = scope {
        record.scope = scope.to_owned();
    }
    if let Some(metadata) = media_metadata_json {
        record.media_metadata_json = metadata.to_owned();
    }
    record.updated_at = now;

    if matches!(scope, Some("library" | "shared")) {
        let settings = read_settings(database, transaction)?;
        match settings {
            None => {
                write_settings(
                    database,
                    transaction,
                    &SettingsRecord {
                        enabled: true,
                        visual_enrichment: false,
                        updated_at: now,
                    },
                )?;
            }
            Some(settings) if settings.visual_enrichment => {
                for asset in &mut assets {
                    if matches!(
                        asset.enrichment_status.as_str(),
                        "not_requested" | "no_vision" | "failed"
                    ) {
                        asset.enrichment_status = "pending".to_owned();
                        asset.enrichment_error = String::new();
                        asset.updated_at = now;
                        write_asset_record(database, transaction, asset, now_unix_ms)?;
                        queue_insert(database, transaction, asset)?;
                    }
                }
            }
            _ => {}
        }
    } else if scope == Some("attachment") {
        for asset in &mut assets {
            if asset.enrichment_status == "pending" {
                queue_delete(database, transaction, asset)?;
                asset.enrichment_status = "not_requested".to_owned();
                asset.updated_at = now;
                write_asset_record(database, transaction, asset, now_unix_ms)?;
            }
        }
    }

    write_document_record(database, transaction, &record, now_unix_ms)?;
    if old_scope != record.scope {
        let chunk_prefix = document_raw(&record.id)?;
        let chunk_rows = scan_prefix(
            database,
            transaction,
            KNOWLEDGE_CHUNK_DOCUMENT_NAMESPACE,
            &chunk_prefix,
            MAX_KNOWLEDGE_CHUNKS_PER_DOCUMENT,
        )?;
        let mut docs = Vec::with_capacity(chunk_rows.len());
        let created_at_ms = (record.updated_at.max(0.0) * 1000.0) as u64;
        let doc_scoped = is_scoped(&record.scope);
        for (chunk_key, _) in chunk_rows {
            let (chunk_document_id, chunk_ordinal) = parse_chunk_key(chunk_key.key_bytes())?;
            if let Some(chunk) =
                read_chunk_record(database, transaction, &chunk_document_id, chunk_ordinal)?
            {
                let hybrid_text = format!(
                    "{}\n{}\n{}\n{}",
                    record.name, chunk.section, chunk.content, chunk.search_text
                );
                if !hybrid_text.trim().is_empty() {
                    docs.push(tofu_harness_index::HybridDoc {
                        id: crate::hybrid_index::knowledge_chunk_doc_id(&record.id, chunk.ordinal),
                        text: hybrid_text,
                        embedding: chunk.embedding.clone(),
                        namespace: record.scope.clone(),
                        metadata: json!({
                            "document_id": record.id,
                            "ordinal": chunk.ordinal,
                            "scoped": doc_scoped,
                        }),
                        created_at_ms,
                    });
                }
            }
        }
        crate::hybrid_index::sync_knowledge_chunks_upsert(
            database,
            transaction,
            transaction.owner_user_id(),
            &docs,
        )?;
    }
    let contribution_after = contribution(&record.scope, &assets);
    adjust_owner_index(
        database,
        transaction,
        contribution_after - contribution_before,
    )?;
    load_metadata(database, transaction, document_id)?
        .map(|metadata| encode_response(&metadata))
        .transpose()
}

fn contribution(scope: &str, assets: &[AssetRecord]) -> i64 {
    if !is_scoped(scope) {
        return 0;
    }
    assets
        .iter()
        .filter(|asset| in_queue_class(&asset.enrichment_status))
        .count() as i64
}

fn document_find_digest(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    digest: &str,
) -> io::Result<Option<Vec<u8>>> {
    let key = owner_key(
        transaction,
        KNOWLEDGE_DIGEST_INDEX_NAMESPACE,
        digest.as_bytes(),
    )?;
    let Some(raw) = database.entity_get(transaction, &key)? else {
        return Ok(None);
    };
    let entries = decode_digest_index(&raw)?;
    let Some((_, document_id)) = entries.first() else {
        return Ok(None);
    };
    load_metadata(database, transaction, document_id)?
        .map(|metadata| encode_response(&metadata))
        .transpose()
}

pub(super) fn document_create(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    document: &ValidatedDocument,
    now_unix_ms: u64,
) -> io::Result<Vec<u8>> {
    let digest_key = owner_key(
        transaction,
        KNOWLEDGE_DIGEST_INDEX_NAMESPACE,
        document.sha256.as_bytes(),
    )?;
    if let Some(raw) = database.entity_get(transaction, &digest_key)? {
        let entries = decode_digest_index(&raw)?;
        if let Some((_, existing_id)) = entries.first() {
            let metadata = load_metadata(database, transaction, existing_id)?.ok_or_else(|| {
                invalid_data("knowledge digest index references a missing document")
            })?;
            return encode_response(&json!({
                "created": false,
                "document": metadata,
            }));
        }
    }
    if read_document_record(database, transaction, &document.id)?.is_some() {
        return Err(conflict(
            "knowledge document id already exists with a different digest",
        ));
    }
    let sequence = next_document_sequence(database, transaction)?;
    insert_document(database, transaction, document, sequence, now_unix_ms)?;
    if document.scope == "library" && read_settings(database, transaction)?.is_none() {
        write_settings(
            database,
            transaction,
            &SettingsRecord {
                enabled: true,
                visual_enrichment: false,
                updated_at: seconds(now_unix_ms),
            },
        )?;
    }
    let metadata = load_metadata(database, transaction, &document.id)?
        .ok_or_else(|| invalid_data("knowledge document disappeared after create"))?;
    encode_response(&json!({
        "created": true,
        "document": metadata,
    }))
}

fn document_replace(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    document: &ValidatedDocument,
    expected_updated_at: Option<f64>,
    now_unix_ms: u64,
) -> io::Result<Option<Vec<u8>>> {
    let Some(current) = read_document_record(database, transaction, &document.id)? else {
        return Ok(None);
    };
    let old_assets = list_document_assets(database, transaction, &document.id)?;
    if expected_updated_at.is_some_and(|expected| {
        current.updated_at != expected
            || current.sha256 != document.sha256
            || current.stored_name != document.stored_name
            || current.scope != document.scope
            || current.created_at != document.created_at
            || current.name != document.name
            || current.size_bytes != document.size_bytes
            || current.media_metadata_json != document.media_metadata_json
            || !old_assets.is_empty()
            || !document.assets.is_empty()
    }) {
        return Err(crate::semantic_executor::conflict_fence(
            "Knowledge document changed before reindex",
        ));
    }
    let mut reindexed;
    let document = if let Some(expected) = expected_updated_at {
        reindexed = document.clone();
        reindexed.updated_at = seconds(now_unix_ms).max(expected.next_up());
        &reindexed
    } else {
        document
    };
    let old_names = old_assets
        .iter()
        .map(|asset| asset.stored_name.clone())
        .collect::<Vec<_>>();
    // The cascade subtracts the old contribution and the insert adds the new
    // one, so the owner index sees exactly the net replace delta.
    cascade_delete_document(database, transaction, &current, &old_assets)?;
    insert_document(
        database,
        transaction,
        document,
        current.sequence,
        now_unix_ms,
    )?;
    let metadata = load_metadata(database, transaction, &document.id)?
        .ok_or_else(|| invalid_data("knowledge document disappeared after replace"))?;
    let mut response = metadata;
    let object = response
        .as_object_mut()
        .ok_or_else(|| invalid_data("knowledge document projection is malformed"))?;
    object.insert(
        "_replaced_asset_names".to_owned(),
        Value::Array(old_names.into_iter().map(Value::String).collect()),
    );
    encode_response(&response).map(Some)
}

/// Resolve and retain an attended Knowledge source in the owning Turn transaction.
pub(crate) fn retain_turn_attachments(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    kind: tofu_contracts::turn_attachments::TurnAttachmentKind,
    attachments: &Value,
    now_unix_ms: u64,
) -> io::Result<Vec<Value>> {
    let ids = kind.submitted_ids(attachments).map_err(invalid_input)?;
    let unavailable = || crate::semantic_executor::conflict_fence(kind.unavailable_message());
    ids.into_iter()
        .map(|id| {
            let record =
                read_document_record(database, transaction, id)?.ok_or_else(unavailable)?;
            let projection = kind
                .projection(id, &metadata_json(&record, &AssetCounts::default()))
                .ok_or_else(unavailable)?;
            let retained_scope = match record.scope.as_str() {
                "draft" => Some("attachment"),
                "library" => Some("shared"),
                _ => None,
            };
            if let Some(retained_scope) = retained_scope {
                document_patch(
                    database,
                    transaction,
                    id,
                    Some(retained_scope),
                    None,
                    None,
                    now_unix_ms,
                )?
                .ok_or_else(unavailable)?;
            }
            Ok(projection)
        })
        .collect()
}

fn document_delete(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    document_id: &str,
    expected_scope: Option<&str>,
    now_unix_ms: u64,
) -> io::Result<Vec<u8>> {
    let Some(record) = read_document_record(database, transaction, document_id)? else {
        return encode_response(&json!({
            "deleted": false,
            "document": Value::Null,
        }));
    };
    if expected_scope.is_some_and(|scope| scope != record.scope) {
        return encode_response(&json!({"deleted": false, "scope_mismatch": true}));
    }
    if expected_scope == Some("library")
        && crate::turn::has_owned_document_attachment(
            database,
            transaction,
            document_id,
            &record.sha256,
        )?
    {
        document_patch(
            database,
            transaction,
            document_id,
            Some("attachment"),
            None,
            None,
            now_unix_ms,
        )?
        .ok_or_else(|| invalid_data("Referenced knowledge document disappeared"))?;
        return encode_response(&json!({"deleted":false,"library_membership_removed":true}));
    }
    let counts = document_asset_counts(database, transaction, document_id)?;
    let assets = list_document_assets(database, transaction, document_id)?;
    let mut document = metadata_json(&record, &counts);
    let object = document
        .as_object_mut()
        .ok_or_else(|| invalid_data("knowledge document projection is malformed"))?;
    object.insert(
        "assets".to_owned(),
        Value::Array(
            assets
                .iter()
                .map(|asset| json!({ "stored_name": asset.stored_name }))
                .collect(),
        ),
    );
    cascade_delete_document(database, transaction, &record, &assets)?;
    encode_response(&json!({
        "deleted": true,
        "document": document,
    }))
}

fn settings_get(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
) -> io::Result<Vec<u8>> {
    let settings = read_settings(database, transaction)?;
    encode_response(&settings_json(settings.as_ref()))
}

pub(super) fn settings_patch(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    enabled: Option<bool>,
    visual_enrichment: Option<bool>,
    now_unix_ms: u64,
) -> io::Result<Vec<u8>> {
    let now = seconds(now_unix_ms);
    let current = read_settings(database, transaction)?.unwrap_or(SettingsRecord {
        enabled: false,
        visual_enrichment: false,
        updated_at: now,
    });
    let next = SettingsRecord {
        enabled: enabled.unwrap_or(current.enabled),
        visual_enrichment: visual_enrichment.unwrap_or(current.visual_enrichment),
        updated_at: now,
    };
    write_settings(database, transaction, &next)?;
    if visual_enrichment == Some(true) {
        let scoped = scoped_document_ids(database, transaction)?;
        for mut asset in scan_owner_assets(database, transaction)? {
            if scoped.contains(&asset.document_id)
                && matches!(
                    asset.enrichment_status.as_str(),
                    "not_requested" | "no_vision" | "failed"
                )
            {
                asset.enrichment_status = "pending".to_owned();
                asset.enrichment_error = String::new();
                asset.updated_at = now;
                write_asset_record(database, transaction, &asset, now_unix_ms)?;
                queue_insert(database, transaction, &asset)?;
            }
        }
        resync_owner_index(database, transaction)?;
    } else if visual_enrichment == Some(false) {
        let scoped = scoped_document_ids(database, transaction)?;
        for mut asset in scan_owner_assets(database, transaction)? {
            if scoped.contains(&asset.document_id) && asset.enrichment_status == "pending" {
                queue_delete(database, transaction, &asset)?;
                asset.enrichment_status = "not_requested".to_owned();
                asset.updated_at = now;
                write_asset_record(database, transaction, &asset, now_unix_ms)?;
            }
        }
        database.entity_delete(transaction, owner_index_entity_key(transaction)?)?;
    }
    encode_response(&json!({
        "enabled": next.enabled,
        "visual_enrichment": next.visual_enrichment,
    }))
}

fn availability(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
) -> io::Result<Vec<u8>> {
    let enabled = read_settings(database, transaction)?
        .map(|settings| settings.enabled)
        .unwrap_or(false);
    let mut available = false;
    if enabled {
        let records = list_document_records(database, transaction)?;
        available = records.iter().any(|record| is_scoped(&record.scope));
    }
    encode_response(&json!({ "available": available }))
}

fn asset_get(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    asset_id: &str,
) -> io::Result<Option<Vec<u8>>> {
    let Some(asset) = read_asset_record(database, transaction, asset_id)? else {
        return Ok(None);
    };
    let Some(document) = read_document_record(database, transaction, &asset.document_id)? else {
        return Err(invalid_data(
            "knowledge asset references a missing document",
        ));
    };
    encode_response(&asset_projection_json(&asset, &document.name)).map(Some)
}

fn enrichment_activity(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
) -> io::Result<Vec<u8>> {
    let scoped = scoped_document_ids(database, transaction)?;
    let mut pending_assets = 0_u64;
    let mut asset_issues = 0_u64;
    for asset in scan_owner_assets(database, transaction)? {
        if !scoped.contains(&asset.document_id) {
            continue;
        }
        if in_queue_class(&asset.enrichment_status) {
            pending_assets += 1;
        }
        if in_issue_class(&asset.enrichment_status) {
            asset_issues += 1;
        }
    }
    let settings = read_settings(database, transaction)?;
    encode_response(&json!({
        "pending_assets": pending_assets,
        "asset_issues": asset_issues,
        "visual_enrichment": settings.is_some_and(|settings| settings.visual_enrichment),
    }))
}

pub(super) fn enrichment_owners(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    limit: u64,
    after_user_id: u64,
) -> io::Result<Vec<u8>> {
    let (_, end) = EntityKey::prefix_range(
        transaction.tenant_id(),
        crate::conversation_header::TENANT_GLOBAL_OWNER_ID,
        KNOWLEDGE_ENRICHMENT_OWNER_INDEX_NAMESPACE,
        b"",
    )?;
    let mut successor = after_user_id.to_be_bytes().to_vec();
    successor.push(0);
    let mut cursor = EntityKey::new(
        transaction.tenant_id(),
        crate::conversation_header::TENANT_GLOBAL_OWNER_ID,
        KNOWLEDGE_ENRICHMENT_OWNER_INDEX_NAMESPACE,
        &successor,
    )?;
    let mut owners = Vec::new();
    loop {
        let page_limit =
            crate::generated_tofudb_ir::MAX_ENTITY_RANGE_ROWS.min(limit as usize - owners.len());
        let rows = database.entity_scan(transaction, &cursor, &end, page_limit)?;
        if rows.is_empty() {
            break;
        }
        let full_page = rows.len() == page_limit;
        let mut successor = rows.last().expect("non-empty page").0.key_bytes().to_vec();
        successor.push(0);
        for (_, value) in rows {
            if value.len() != 16 {
                return Err(invalid_data(
                    "knowledge enrichment owner index is malformed",
                ));
            }
            if decode_owner_index(&value)? == 0 {
                continue;
            }
            let owner = u64::from_be_bytes(value[0..8].try_into().expect("length checked"));
            owners.push(owner);
        }
        if owners.len() as u64 == limit || !full_page {
            break;
        }
        cursor = EntityKey::new(
            transaction.tenant_id(),
            crate::conversation_header::TENANT_GLOBAL_OWNER_ID,
            KNOWLEDGE_ENRICHMENT_OWNER_INDEX_NAMESPACE,
            &successor,
        )?;
    }
    encode_response(&Value::Array(owners.into_iter().map(Value::from).collect()))
}

fn asset_claim(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    now_unix_ms: u64,
) -> io::Result<Option<Vec<u8>>> {
    if !read_settings(database, transaction)?.is_some_and(|settings| settings.visual_enrichment) {
        return Ok(None);
    }
    let now = seconds(now_unix_ms);
    let stale_before = now - tofu_contracts::knowledge_enrichment::CLAIM_LEASE_SECONDS as f64;
    let entries = scan_prefix(
        database,
        transaction,
        KNOWLEDGE_ENRICHMENT_QUEUE_NAMESPACE,
        b"",
        MAX_KNOWLEDGE_CLAIM_SCAN_ROWS,
    )?;
    for (_, asset_id) in entries {
        let asset_id = String::from_utf8(asset_id)
            .map_err(|_| invalid_data("knowledge enrichment queue value is not UTF-8"))?;
        let Some(mut asset) = read_asset_record(database, transaction, &asset_id)? else {
            return Err(invalid_data(
                "knowledge enrichment queue references a missing asset",
            ));
        };
        let eligible = asset.enrichment_status == "pending"
            || (asset.enrichment_status == "running" && asset.updated_at < stale_before);
        if !eligible {
            continue;
        }
        let Some(document) = read_document_record(database, transaction, &asset.document_id)?
        else {
            return Err(invalid_data(
                "knowledge asset references a missing document",
            ));
        };
        if !is_scoped(&document.scope) {
            continue;
        }
        asset.enrichment_status = "running".to_owned();
        asset.enrichment_error = String::new();
        asset.updated_at = now;
        write_asset_record(database, transaction, &asset, now_unix_ms)?;
        return encode_response(&asset_projection_json(&asset, &document.name)).map(Some);
    }
    Ok(None)
}

fn asset_update(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    asset_id: &str,
    updates: &[(String, String)],
    expected_claim_updated_at: Option<f64>,
    chunk_content: Option<&Value>,
    chunk_search_text: Option<&Value>,
    now_unix_ms: u64,
) -> io::Result<Vec<u8>> {
    let Some(mut asset) = read_asset_record(database, transaction, asset_id)? else {
        return encode_response(&json!({ "updated": false }));
    };
    if expected_claim_updated_at.is_some_and(|expected| {
        asset.enrichment_status != "running" || asset.updated_at != expected
    }) {
        return Err(conflict("Knowledge asset claim changed before settlement"));
    }
    let Some(document) = read_document_record(database, transaction, &asset.document_id)? else {
        return Err(invalid_data(
            "knowledge asset references a missing document",
        ));
    };
    let now = seconds(now_unix_ms);
    let was_in_queue = in_queue_class(&asset.enrichment_status);
    for (field, value) in updates {
        match field.as_str() {
            "caption" => asset.caption = value.clone(),
            "ocr_text" => asset.ocr_text = value.clone(),
            "description" => asset.description = value.clone(),
            "enrichment_status" => asset.enrichment_status = value.clone(),
            "enrichment_model" => asset.enrichment_model = value.clone(),
            "enrichment_error" => asset.enrichment_error = value.clone(),
            _ => return Err(invalid_input("knowledge asset update field is immutable")),
        }
    }
    asset.updated_at = now;
    let is_in_queue = in_queue_class(&asset.enrichment_status);
    match (was_in_queue, is_in_queue) {
        (true, false) => queue_delete(database, transaction, &asset)?,
        (false, true) => queue_insert(database, transaction, &asset)?,
        _ => {}
    }
    write_asset_record(database, transaction, &asset, now_unix_ms)?;
    if is_scoped(&document.scope) {
        adjust_owner_index(
            database,
            transaction,
            is_in_queue as i64 - was_in_queue as i64,
        )?;
    }

    let content = match chunk_content {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text.clone()),
        Some(_) => {
            return Err(invalid_input(
                "knowledge enriched chunk content is not text",
            ));
        }
    };
    let new_search_text = match chunk_search_text {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text.clone()),
        Some(_) => {
            return Err(invalid_input(
                "knowledge enriched chunk search text is not text",
            ));
        }
    };
    if content.is_some() || new_search_text.is_some() {
        // Legacy rewrites every chunk linked to the asset inside its own
        // document; the term postings are rebuilt only when search_text is
        // supplied.
        let reverse_prefix = asset_raw(asset_id)?;
        let reverse_rows = scan_prefix(
            database,
            transaction,
            KNOWLEDGE_ASSET_CHUNK_REVERSE_NAMESPACE,
            &reverse_prefix,
            MAX_KNOWLEDGE_SEARCH_POSTINGS_SCAN,
        )?;
        for (key, _) in reverse_rows {
            let (chunk_document_id, chunk_ordinal) = parse_reverse_key(key.key_bytes(), asset_id)?;
            if chunk_document_id != asset.document_id {
                return Err(invalid_data(
                    "knowledge reverse link references a foreign document",
                ));
            }
            let Some(mut chunk) =
                read_chunk_record(database, transaction, &chunk_document_id, chunk_ordinal)?
            else {
                return Err(invalid_data(
                    "knowledge reverse link references a missing chunk",
                ));
            };
            if let Some(text) = &content {
                chunk.content = text.clone();
            }
            if let Some(text) = &new_search_text {
                chunk.search_text = text.clone();
                let terms = search_terms(&chunk.search_text)?;
                for term in &chunk.terms {
                    database.entity_delete(
                        transaction,
                        owner_key(
                            transaction,
                            KNOWLEDGE_TERM_NAMESPACE,
                            &term_raw(term, &chunk_document_id, chunk_ordinal)?,
                        )?,
                    )?;
                }
                for term in &terms {
                    let mut value = Vec::with_capacity(chunk_document_id.len() + 6);
                    push_text(&mut value, &chunk_document_id)?;
                    value.extend_from_slice(&(chunk_ordinal as u32).to_be_bytes());
                    database.entity_put(
                        transaction,
                        owner_key(
                            transaction,
                            KNOWLEDGE_TERM_NAMESPACE,
                            &term_raw(term, &chunk_document_id, chunk_ordinal)?,
                        )?,
                        value,
                    )?;
                }
                chunk.terms = terms;
            }
            write_chunk_record(
                database,
                transaction,
                &chunk_document_id,
                &chunk,
                now_unix_ms,
            )?;
            let hybrid_text = format!(
                "{}\n{}\n{}\n{}",
                document.name, chunk.section, chunk.content, chunk.search_text
            );
            if !hybrid_text.trim().is_empty() {
                let doc = tofu_harness_index::HybridDoc {
                    id: crate::hybrid_index::knowledge_chunk_doc_id(
                        &chunk_document_id,
                        chunk.ordinal,
                    ),
                    text: hybrid_text,
                    embedding: chunk.embedding.clone(),
                    namespace: document.scope.clone(),
                    metadata: json!({
                        "document_id": chunk_document_id,
                        "ordinal": chunk.ordinal,
                        "scoped": is_scoped(&document.scope),
                    }),
                    created_at_ms: (document.updated_at.max(0.0) * 1000.0) as u64,
                };
                crate::hybrid_index::sync_knowledge_chunks_upsert(
                    database,
                    transaction,
                    transaction.owner_user_id(),
                    &[doc],
                )?;
            }
        }
    }
    encode_response(&json!({
        "updated": true,
        "asset": asset_projection_json(&asset, &document.name),
    }))
}

fn parse_reverse_key(key_bytes: &[u8], asset_id: &str) -> io::Result<(String, u64)> {
    let prefix_length = 2 + asset_id.len();
    if key_bytes.len() < prefix_length {
        return Err(invalid_data("knowledge reverse link key is truncated"));
    }
    let (document_id, consumed) = read_text(&key_bytes[prefix_length..])?;
    let rest = &key_bytes[prefix_length + consumed..];
    if rest.len() != 4 {
        return Err(invalid_data("knowledge reverse link key is truncated"));
    }
    Ok((
        document_id,
        u32::from_be_bytes(rest.try_into().expect("length checked")) as u64,
    ))
}

fn assets_mark_no_vision(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    now_unix_ms: u64,
) -> io::Result<Vec<u8>> {
    let now = seconds(now_unix_ms);
    let scoped = scoped_document_ids(database, transaction)?;
    let mut changed = 0_i64;
    for mut asset in scan_owner_assets(database, transaction)? {
        if scoped.contains(&asset.document_id) && asset.enrichment_status == "pending" {
            queue_delete(database, transaction, &asset)?;
            asset.enrichment_status = "no_vision".to_owned();
            asset.enrichment_error = "No configured vision model".to_owned();
            asset.updated_at = now;
            write_asset_record(database, transaction, &asset, now_unix_ms)?;
            changed += 1;
        }
    }
    adjust_owner_index(database, transaction, -changed)?;
    encode_response(&json!({ "changed": changed }))
}

pub(super) fn catalog_name_matches(name: &str, folded_needle: &[u32]) -> bool {
    // Legacy: LOWER(d.name) LIKE '%<casefold(query)>%' ESCAPE '!' under
    // ENABLE_ICU — ASCII-only LOWER, then per-codepoint simple folding of
    // both LIKE operands.
    if folded_needle.is_empty() {
        return true;
    }
    let folded: Vec<u32> = name
        .chars()
        .map(|character| {
            crate::generated_unicode_simple_fold::simple_case_fold(
                character.to_ascii_lowercase() as u32
            )
        })
        .collect();
    folded_needle.len() <= folded.len()
        && folded
            .windows(folded_needle.len())
            .any(|window| window == folded_needle)
}

fn catalog(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    page: u64,
    page_size: u64,
    query: &str,
    category: &str,
    sort: &str,
) -> io::Result<Vec<u8>> {
    let records = list_document_records(database, transaction)?;
    let owner_assets = scan_owner_assets(database, transaction)?;
    let counts = counts_by_document(&owner_assets);
    let scoped: Vec<&DocumentRecord> = records
        .iter()
        .filter(|record| is_scoped(&record.scope))
        .collect();

    let folded_needle: Vec<u32> = python_casefold(query)
        .chars()
        .map(|character| crate::generated_unicode_simple_fold::simple_case_fold(character as u32))
        .collect();
    let mut filtered: Vec<&DocumentRecord> = scoped
        .iter()
        .copied()
        .filter(|record| catalog_name_matches(&record.name, &folded_needle))
        .filter(|record| category == "all" || category_of(&record.kind) == category)
        .collect();
    let total_items = filtered.len() as u64;
    let total_pages = std::cmp::max(1, total_items.saturating_add(page_size - 1) / page_size);
    let bounded_page = page.min(total_pages);
    let offset = (bounded_page - 1).saturating_mul(page_size);
    match sort {
        "created_desc" => filtered.sort_by(|left, right| {
            right
                .created_at
                .partial_cmp(&left.created_at)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| right.id.cmp(&left.id))
        }),
        "name_asc" => filtered.sort_by(|left, right| {
            left.name
                .to_ascii_lowercase()
                .cmp(&right.name.to_ascii_lowercase())
                .then_with(|| left.id.cmp(&right.id))
        }),
        "size_desc" => filtered.sort_by(|left, right| {
            right
                .size_bytes
                .cmp(&left.size_bytes)
                .then_with(|| right.id.cmp(&left.id))
        }),
        _ => filtered.sort_by(|left, right| {
            right
                .updated_at
                .partial_cmp(&left.updated_at)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| right.id.cmp(&left.id))
        }),
    }
    let empty = AssetCounts {
        total: 0,
        pending: 0,
        issues: 0,
    };
    let documents = filtered
        .iter()
        .skip(offset as usize)
        .take(page_size as usize)
        .map(|record| {
            let mut row = metadata_json(record, counts.get(&record.id).unwrap_or(&empty));
            let object = row
                .as_object_mut()
                .expect("metadata projection is an object");
            object.insert(
                "category".to_owned(),
                Value::String(category_of(&record.kind).to_owned()),
            );
            row
        })
        .collect::<Vec<_>>();

    let mut totals = json!({
        "documents": scoped.len() as u64,
        "chunks": 0_u64,
        "assets": 0_u64,
        "pending_assets": 0_u64,
        "asset_issues": 0_u64,
        "text_chars": 0_u64,
        "size_bytes": 0_u64,
    });
    let totals_object = totals
        .as_object_mut()
        .expect("totals projection is an object");
    let mut chunks_total = 0_u64;
    let mut text_chars_total = 0_u64;
    let mut size_bytes_total = 0_u64;
    for record in &scoped {
        chunks_total = chunks_total.saturating_add(record.chunk_count);
        text_chars_total = text_chars_total.saturating_add(record.text_chars);
        size_bytes_total = size_bytes_total.saturating_add(record.size_bytes);
    }
    totals_object.insert("chunks".to_owned(), Value::from(chunks_total));
    totals_object.insert("text_chars".to_owned(), Value::from(text_chars_total));
    totals_object.insert("size_bytes".to_owned(), Value::from(size_bytes_total));
    let scoped_ids: HashSet<&str> = scoped.iter().map(|record| record.id.as_str()).collect();
    let mut assets_total = 0_u64;
    let mut pending_total = 0_u64;
    let mut issues_total = 0_u64;
    for asset in &owner_assets {
        if !scoped_ids.contains(asset.document_id.as_str()) {
            continue;
        }
        assets_total += 1;
        if in_queue_class(&asset.enrichment_status) {
            pending_total += 1;
        }
        if in_issue_class(&asset.enrichment_status) {
            issues_total += 1;
        }
    }
    totals_object.insert("assets".to_owned(), Value::from(assets_total));
    totals_object.insert("pending_assets".to_owned(), Value::from(pending_total));
    totals_object.insert("asset_issues".to_owned(), Value::from(issues_total));

    let mut facet_counts: HashMap<&'static str, u64> = HashMap::new();
    for record in &scoped {
        *facet_counts.entry(category_of(&record.kind)).or_insert(0) += 1;
    }
    let mut facets = facet_counts.into_iter().collect::<Vec<_>>();
    facets.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(right.0)));
    let facets = facets
        .into_iter()
        .map(|(facet_category, count)| json!({ "category": facet_category, "count": count }))
        .collect::<Vec<_>>();

    let settings = read_settings(database, transaction)?;
    let enabled = settings.is_some_and(|settings| settings.enabled);
    let available = enabled && scoped.len() as u64 > 0;
    encode_response(&json!({
        "enabled": enabled,
        "visual_enrichment": settings.is_some_and(|settings| settings.visual_enrichment),
        "available": available,
        "documents": documents,
        "totals": totals,
        "facets": facets,
        "pagination": {
            "page": bounded_page,
            "page_size": page_size,
            "total_items": total_items,
            "total_pages": total_pages,
            "has_previous": bounded_page > 1,
            "has_next": bounded_page < total_pages,
        },
        "filters": {
            "query": query,
            "category": category,
            "sort": sort,
        },
    }))
}

fn search_candidates(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    tokens: &[String],
    document_id: &str,
    limit: u64,
    query: Option<&str>,
    embedding: Option<&[f32]>,
) -> io::Result<Vec<u8>> {
    let query_text = query
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            if tokens.is_empty() {
                None
            } else {
                Some(tokens.join(" "))
            }
        });
    let query_embedding = embedding.filter(|e| !e.is_empty()).map(|e| e.to_vec());
    if query_text.is_none() && query_embedding.is_none() {
        return encode_response(&Value::Array(Vec::new()));
    }

    // 1. Primary path: persistent transactional `tofu-harness-index` BM25+HNSW
    //    hybrid index (`knowledge_chunks_v1`), accelerated by `HybridReadCache`.
    let mut metadata_eq = std::collections::BTreeMap::new();
    if !document_id.is_empty() {
        metadata_eq.insert(
            "document_id".to_owned(),
            Value::String(document_id.to_owned()),
        );
    } else {
        metadata_eq.insert("scoped".to_owned(), Value::Bool(true));
    }
    let hybrid_query = tofu_harness_index::HybridQuery {
        text: query_text.clone(),
        embedding: query_embedding,
        namespace: None,
        metadata_eq,
        limit: limit as usize,
        ..tofu_harness_index::HybridQuery::default()
    };
    let owner_user_id = transaction.owner_user_id();
    let hybrid_hits = match crate::hybrid_index::search_documents(
        database,
        transaction,
        owner_user_id,
        crate::hybrid_index::KNOWLEDGE_CHUNKS_NAMESPACE,
        &hybrid_query,
    ) {
        Ok(hits) => hits,
        Err(
            tofu_harness_index::IndexError::DimensionMismatch { .. }
            | tofu_harness_index::IndexError::InvalidVector(_),
        ) if hybrid_query.text.is_some() => {
            let mut text_only = hybrid_query;
            text_only.embedding = None;
            crate::hybrid_index::search_documents(
                database,
                transaction,
                owner_user_id,
                crate::hybrid_index::KNOWLEDGE_CHUNKS_NAMESPACE,
                &text_only,
            )
            .unwrap_or_default()
        }
        Err(_) => Vec::new(),
    };

    if !hybrid_hits.is_empty() {
        let mut document_cache: HashMap<String, Option<DocumentRecord>> = HashMap::new();
        let mut rows = Vec::with_capacity(hybrid_hits.len());
        for hit in hybrid_hits {
            let Some(candidate_doc_id) = hit
                .metadata
                .get("document_id")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| hit.doc_id.rsplit_once(':').map(|(d, _)| d.to_owned()))
            else {
                continue;
            };
            let Some(chunk_ordinal) =
                hit.metadata
                    .get("ordinal")
                    .and_then(Value::as_u64)
                    .or_else(|| {
                        hit.doc_id
                            .rsplit_once(':')
                            .and_then(|(_, ord)| ord.parse::<u64>().ok())
                    })
            else {
                continue;
            };
            if !document_id.is_empty() && candidate_doc_id != document_id {
                continue;
            }
            let document = match document_cache.get(&candidate_doc_id) {
                Some(cached) => cached.clone(),
                None => {
                    let loaded = read_document_record(database, transaction, &candidate_doc_id)?;
                    document_cache.insert(candidate_doc_id.clone(), loaded.clone());
                    loaded
                }
            };
            let Some(document) = document else {
                continue;
            };
            if document_id.is_empty() && !is_scoped(&document.scope) {
                continue;
            }
            let Some(chunk) =
                read_chunk_record(database, transaction, &document.id, chunk_ordinal)?
            else {
                continue;
            };
            let next = read_chunk_record(database, transaction, &document.id, chunk_ordinal + 1)?;
            let refs = list_chunk_refs(database, transaction, &document.id, chunk_ordinal)?;
            let mut assets = Vec::with_capacity(refs.len());
            for reference in refs {
                if let Some(asset) = read_asset_record(database, transaction, &reference.id)? {
                    assets.push(asset_json(&asset));
                }
            }
            let matched_terms = if !hit.matched_terms.is_empty() {
                hit.matched_terms.len() as u64
            } else {
                tokens
                    .iter()
                    .filter(|t| chunk.terms.iter().any(|ct| ct == *t))
                    .count() as u64
            };
            // Negative BM25 convention mirrors SQLite FTS5 (`(-bm25_score).max(0.0)`
            // in `tofu-knowledge-studio` and `routes/knowledge.rs`).
            let bm25_score = hit.bm25_score.map(|s| -s.max(0.0)).unwrap_or(0.0);
            rows.push(json!({
                "document_id": document.id,
                "name": document.name,
                "kind": document.kind,
                "ordinal": chunk_ordinal,
                "section": chunk.section,
                "location": chunk.location,
                "content": chunk.content,
                "next_content": next.as_ref().map_or("", |chunk| chunk.content.as_str()),
                "next_section": next.as_ref().map_or("", |chunk| chunk.section.as_str()),
                "assets": assets,
                "matched_terms": matched_terms,
                "bm25_score": bm25_score,
                "vector_score": hit.vector_score,
                "rrf_score": hit.rrf_score,
                "hybrid_score": hit.score,
            }));
        }
        if !rows.is_empty() {
            return encode_response(&Value::Array(rows));
        }
    }

    // 2. Fallback for legacy pre-index documents stored only in `KNOWLEDGE_TERM_NAMESPACE`.
    if tokens.is_empty() {
        return encode_response(&Value::Array(Vec::new()));
    }
    let mut matched: HashMap<(String, u64), u64> = HashMap::new();
    let mut document_cache: HashMap<String, Option<DocumentRecord>> = HashMap::new();
    let mut scanned = 0_usize;
    for token in tokens {
        let mut prefix = Vec::with_capacity(token.len() + 2);
        push_text(&mut prefix, token)?;
        let remaining = MAX_KNOWLEDGE_SEARCH_POSTINGS_SCAN
            .checked_sub(scanned)
            .ok_or_else(|| {
                crate::resource_exhaustion::domain_bound(
                    "knowledge search exceeds its posting scan bound",
                )
            })?;
        let rows = scan_prefix(
            database,
            transaction,
            KNOWLEDGE_TERM_NAMESPACE,
            &prefix,
            remaining,
        )?;
        scanned = scanned.saturating_add(rows.len());
        for (_, value) in rows {
            let (candidate_document_id, consumed) = read_text(&value)?;
            if value.len() != consumed + 4 {
                return Err(invalid_data("knowledge search posting is malformed"));
            }
            let chunk_ordinal =
                u32::from_be_bytes(value[consumed..].try_into().expect("length checked")) as u64;
            if !document_id.is_empty() {
                if candidate_document_id != document_id {
                    continue;
                }
            } else {
                let document = match document_cache.get(&candidate_document_id) {
                    Some(cached) => cached,
                    None => {
                        document_cache.insert(
                            candidate_document_id.clone(),
                            read_document_record(database, transaction, &candidate_document_id)?,
                        );
                        document_cache
                            .get(&candidate_document_id)
                            .expect("cache entry just inserted")
                    }
                };
                let Some(document) = document else {
                    continue;
                };
                if !is_scoped(&document.scope) {
                    continue;
                }
            }
            *matched
                .entry((candidate_document_id, chunk_ordinal))
                .or_insert(0) += 1;
        }
    }
    if matched.is_empty() {
        return encode_response(&Value::Array(Vec::new()));
    }
    // Candidate ranking: matched_terms DESC, document updated_at DESC,
    // document_id ASC, chunk_ordinal ASC — the legacy GROUP BY ORDER BY.
    let mut candidates = Vec::with_capacity(matched.len());
    for ((candidate_document_id, chunk_ordinal), matched_terms) in matched {
        let document = match document_cache.get(&candidate_document_id) {
            Some(cached) => cached.clone(),
            None => read_document_record(database, transaction, &candidate_document_id)?,
        };
        let Some(document) = document else {
            continue;
        };
        candidates.push((document, chunk_ordinal, matched_terms));
    }
    candidates.sort_by(|left, right| {
        right
            .2
            .cmp(&left.2)
            .then_with(|| {
                right
                    .0
                    .updated_at
                    .partial_cmp(&left.0.updated_at)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| left.0.id.cmp(&right.0.id))
            .then_with(|| left.1.cmp(&right.1))
    });
    candidates.truncate(limit as usize);

    let mut rows = Vec::with_capacity(candidates.len());
    for (document, chunk_ordinal, matched_terms) in candidates {
        let Some(chunk) = read_chunk_record(database, transaction, &document.id, chunk_ordinal)?
        else {
            return Err(invalid_data("knowledge search candidate chunk is missing"));
        };
        let next = read_chunk_record(database, transaction, &document.id, chunk_ordinal + 1)?;
        let refs = list_chunk_refs(database, transaction, &document.id, chunk_ordinal)?;
        let mut assets = Vec::with_capacity(refs.len());
        for reference in refs {
            // Legacy joins the link to the asset row; a link whose asset is
            // gone contributes no row.
            if let Some(asset) = read_asset_record(database, transaction, &reference.id)? {
                assets.push(asset_json(&asset));
            }
        }
        rows.push(json!({
            "document_id": document.id,
            "name": document.name,
            "kind": document.kind,
            "ordinal": chunk_ordinal,
            "section": chunk.section,
            "location": chunk.location,
            "content": chunk.content,
            "next_content": next.as_ref().map_or("", |chunk| chunk.content.as_str()),
            "next_section": next.as_ref().map_or("", |chunk| chunk.section.as_str()),
            "assets": assets,
            "matched_terms": matched_terms,
            "bm25_score": 0,
        }));
    }
    encode_response(&Value::Array(rows))
}

fn owner_clear(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
) -> io::Result<Vec<u8>> {
    let records = list_document_records(database, transaction)?;
    let deleted_documents = records.len() as u64;
    for record in &records {
        let assets = list_document_assets(database, transaction, &record.id)?;
        cascade_delete_document(database, transaction, record, &assets)?;
    }
    database.entity_delete(
        transaction,
        owner_key(transaction, KNOWLEDGE_SETTINGS_NAMESPACE, SETTINGS_KEY)?,
    )?;
    database.entity_delete(
        transaction,
        owner_key(
            transaction,
            KNOWLEDGE_SETTINGS_NAMESPACE,
            DOCUMENT_SEQUENCE_KEY,
        )?,
    )?;
    database.entity_delete(transaction, owner_index_entity_key(transaction)?)?;
    encode_response(&json!({ "deleted_documents": deleted_documents }))
}

pub(crate) fn execute(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    request: &KnowledgeRequest,
) -> io::Result<Option<Vec<u8>>> {
    request.validate()?;
    match request {
        KnowledgeRequest::DocumentList => document_list(database, transaction).map(Some),
        KnowledgeRequest::DocumentGet { document_id } => {
            document_get(database, transaction, document_id)
        }
        KnowledgeRequest::DocumentMetadata { document_id } => {
            document_metadata(database, transaction, document_id)
        }
        KnowledgeRequest::DocumentAssets {
            document_id,
            offset,
            limit,
        } => document_assets(database, transaction, document_id, *offset, *limit),
        KnowledgeRequest::DocumentContent {
            document_id,
            offset,
            limit,
        } => document_content(database, transaction, document_id, *offset, *limit),
        KnowledgeRequest::DocumentPatch {
            document_id,
            expected_scope_and_digest,
            scope,
            media_metadata_json,
            now_unix_ms,
        } => document_patch(
            database,
            transaction,
            document_id,
            scope.as_deref(),
            expected_scope_and_digest
                .as_ref()
                .map(|(scope, digest)| (scope.as_str(), digest.as_str())),
            media_metadata_json.as_deref(),
            *now_unix_ms,
        ),
        KnowledgeRequest::DocumentFindDigest { sha256 } => {
            document_find_digest(database, transaction, sha256)
        }
        KnowledgeRequest::DocumentCreate {
            document,
            now_unix_ms,
        } => document_create(database, transaction, document, *now_unix_ms).map(Some),
        KnowledgeRequest::DocumentReplace {
            document,
            expected_updated_at,
            now_unix_ms,
        } => document_replace(
            database,
            transaction,
            document,
            *expected_updated_at,
            *now_unix_ms,
        ),
        KnowledgeRequest::DocumentDelete {
            document_id,
            expected_scope,
            now_unix_ms,
        } => document_delete(
            database,
            transaction,
            document_id,
            expected_scope.as_deref(),
            *now_unix_ms,
        )
        .map(Some),
        KnowledgeRequest::SettingsGet => settings_get(database, transaction).map(Some),
        KnowledgeRequest::SettingsPatch {
            enabled,
            visual_enrichment,
            now_unix_ms,
        } => settings_patch(
            database,
            transaction,
            *enabled,
            *visual_enrichment,
            *now_unix_ms,
        )
        .map(Some),
        KnowledgeRequest::Availability => availability(database, transaction).map(Some),
        KnowledgeRequest::AssetGet { asset_id } => asset_get(database, transaction, asset_id),
        KnowledgeRequest::EnrichmentActivity => {
            enrichment_activity(database, transaction).map(Some)
        }
        KnowledgeRequest::EnrichmentOwners {
            limit,
            after_user_id,
        } => enrichment_owners(database, transaction, *limit, *after_user_id).map(Some),
        KnowledgeRequest::AssetClaim { now_unix_ms } => {
            asset_claim(database, transaction, *now_unix_ms)
        }
        KnowledgeRequest::AssetUpdate {
            asset_id,
            updates,
            expected_claim_updated_at,
            chunk_content,
            chunk_search_text,
            now_unix_ms,
        } => asset_update(
            database,
            transaction,
            asset_id,
            updates,
            *expected_claim_updated_at,
            chunk_content.as_ref(),
            chunk_search_text.as_ref(),
            *now_unix_ms,
        )
        .map(Some),
        KnowledgeRequest::AssetsMarkNoVision { now_unix_ms } => {
            assets_mark_no_vision(database, transaction, *now_unix_ms).map(Some)
        }
        KnowledgeRequest::Catalog {
            page,
            page_size,
            query,
            category,
            sort,
        } => catalog(
            database,
            transaction,
            *page,
            *page_size,
            query,
            category,
            sort,
        )
        .map(Some),
        KnowledgeRequest::SearchCandidates {
            tokens,
            document_id,
            limit,
            query,
            embedding,
        } => search_candidates(
            database,
            transaction,
            tokens,
            document_id,
            *limit,
            query.as_deref(),
            embedding.as_deref(),
        )
        .map(Some),
        KnowledgeRequest::OwnerClear => owner_clear(database, transaction).map(Some),
    }
}
