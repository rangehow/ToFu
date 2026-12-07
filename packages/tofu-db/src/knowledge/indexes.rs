use std::collections::HashMap;
use std::collections::HashSet;
use std::io;
use serde_json::json;
use serde_json::Value;
use crate::authority::AuthorityDatabase;
use crate::authority::AuthorityTransaction;
use crate::generated_tofudb_ir::KNOWLEDGE_ASSET_DOCUMENT_NAMESPACE;
use crate::generated_tofudb_ir::KNOWLEDGE_ASSET_ORDINAL_INDEX_NAMESPACE;
use crate::generated_tofudb_ir::KNOWLEDGE_CHUNK_ASSET_LINK_NAMESPACE;
use crate::generated_tofudb_ir::KNOWLEDGE_DIGEST_INDEX_NAMESPACE;
use crate::generated_tofudb_ir::KNOWLEDGE_DOCUMENT_NAMESPACE;
use crate::generated_tofudb_ir::KNOWLEDGE_ENRICHMENT_QUEUE_NAMESPACE;
use crate::generated_tofudb_ir::KNOWLEDGE_SETTINGS_NAMESPACE;
use crate::generated_tofudb_ir::MAX_KNOWLEDGE_ASSETS_PER_DOCUMENT;
use crate::generated_tofudb_ir::MAX_KNOWLEDGE_ASSET_DOCUMENT_BYTES;
use crate::generated_tofudb_ir::MAX_KNOWLEDGE_CATALOG_SCAN_DOCUMENTS;
use crate::generated_tofudb_ir::MAX_KNOWLEDGE_DOCUMENT_BYTES;
use crate::generated_tofudb_ir::MAX_KNOWLEDGE_OWNER_ASSET_ROWS;
use crate::generated_tofudb_ir::MAX_KNOWLEDGE_SEARCH_POSTINGS_SCAN;
use crate::versioned_document;
use super::{ASSET_LOGICAL_NAMESPACE, AssetRecord, ChunkRecord, DOCUMENT_LOGICAL_NAMESPACE, DOCUMENT_SEQUENCE_KEY, DocumentRecord, SettingsRecord, ValidatedAssetRef, document_raw, in_issue_class, in_queue_class, invalid_data, invalid_input, is_scoped, owner_index_entity_key, owner_key, push_text, queue_raw, read_asset_record, read_document_record, read_settings, read_text, scan_prefix};

pub(super) fn next_document_sequence(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
) -> io::Result<u64> {
    let key = owner_key(
        transaction,
        KNOWLEDGE_SETTINGS_NAMESPACE,
        DOCUMENT_SEQUENCE_KEY,
    )?;
    let current = match database.entity_get(transaction, &key)? {
        None => 0,
        Some(raw) if raw.len() == 8 => u64::from_le_bytes(raw.try_into().expect("length checked")),
        Some(_) => return Err(invalid_data("knowledge document sequence is malformed")),
    };
    let next = current
        .checked_add(1)
        .ok_or_else(|| invalid_data("knowledge document sequence overflow"))?;
    database.entity_put(transaction, key, next.to_le_bytes().to_vec())?;
    Ok(current)
}


// ---------------------------------------------------------------------------
// Derived index maintenance. Every helper preserves the invariant that the
// queue holds exactly the pending/running assets and that the tenant-global
// owner entry exists exactly for (visual_enrichment AND scoped pending/
// running count > 0).
// ---------------------------------------------------------------------------

pub(super) fn queue_insert(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    asset: &AssetRecord,
) -> io::Result<()> {
    if !in_queue_class(&asset.enrichment_status) {
        return Ok(());
    }
    let raw = queue_raw(
        &asset.kind,
        asset.created_at,
        &asset.document_id,
        asset.ordinal,
    )?;
    database.entity_put(
        transaction,
        owner_key(transaction, KNOWLEDGE_ENRICHMENT_QUEUE_NAMESPACE, &raw)?,
        asset.id.as_bytes().to_vec(),
    )
}


pub(super) fn queue_delete(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    asset: &AssetRecord,
) -> io::Result<()> {
    let raw = queue_raw(
        &asset.kind,
        asset.created_at,
        &asset.document_id,
        asset.ordinal,
    )?;
    database.entity_delete(
        transaction,
        owner_key(transaction, KNOWLEDGE_ENRICHMENT_QUEUE_NAMESPACE, &raw)?,
    )
}


pub(super) fn decode_owner_index(raw: &[u8]) -> io::Result<u64> {
    if raw.len() != 16 {
        return Err(invalid_data(
            "knowledge enrichment owner index is malformed",
        ));
    }
    Ok(u64::from_le_bytes(
        raw[8..16].try_into().expect("length checked"),
    ))
}


pub(super) fn adjust_owner_index(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    delta: i64,
) -> io::Result<()> {
    if delta == 0 {
        return Ok(());
    }
    let visual_enrichment = read_settings(database, transaction)?
        .map(|settings| settings.visual_enrichment)
        .unwrap_or(false);
    let key = owner_index_entity_key(transaction)?;
    if !visual_enrichment {
        // Without consent the owner is never eligible; the entry is already
        // absent by invariant, so the delete is a defensive no-op.
        database.entity_delete(transaction, key)?;
        return Ok(());
    }
    let current = match database.entity_get(transaction, &key)? {
        None => 0,
        Some(raw) => decode_owner_index(&raw)?,
    };
    let next = i64::try_from(current)
        .ok()
        .and_then(|current| current.checked_add(delta))
        .filter(|next| *next >= 0)
        .ok_or_else(|| invalid_data("knowledge enrichment owner count underflow"))?;
    if next > 0 {
        let mut value = Vec::with_capacity(16);
        value.extend_from_slice(&transaction.owner_user_id().to_be_bytes());
        value.extend_from_slice(&(next as u64).to_le_bytes());
        database.entity_put(transaction, key, value)?;
    } else {
        database.entity_delete(transaction, key)?;
    }
    Ok(())
}


pub(super) fn resync_owner_index(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
) -> io::Result<()> {
    let scoped = scoped_document_ids(database, transaction)?;
    let mut count = 0_u64;
    for asset in scan_owner_assets(database, transaction)? {
        if scoped.contains(&asset.document_id) && in_queue_class(&asset.enrichment_status) {
            count = count.checked_add(1).ok_or_else(|| {
                crate::resource_exhaustion::accounting_overflow(
                    "knowledge owner asset count overflow",
                )
            })?;
        }
    }
    let key = owner_index_entity_key(transaction)?;
    if count > 0 {
        let mut value = Vec::with_capacity(16);
        value.extend_from_slice(&transaction.owner_user_id().to_be_bytes());
        value.extend_from_slice(&count.to_le_bytes());
        database.entity_put(transaction, key, value)?;
    } else {
        database.entity_delete(transaction, key)?;
    }
    Ok(())
}


// ---------------------------------------------------------------------------
// Enumeration helpers.
// ---------------------------------------------------------------------------

pub(super) fn list_document_records(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
) -> io::Result<Vec<DocumentRecord>> {
    let rows = scan_prefix(
        database,
        transaction,
        KNOWLEDGE_DOCUMENT_NAMESPACE,
        b"",
        MAX_KNOWLEDGE_CATALOG_SCAN_DOCUMENTS,
    )?;
    let mut records = Vec::with_capacity(rows.len());
    for (key, _) in rows {
        let (document_id, _) = read_text(key.key_bytes())
            .map_err(|_| invalid_data("knowledge document key is malformed"))?;
        let Some(raw) = versioned_document::get_value_with_blob_owner_bounded(
            database,
            transaction,
            &key,
            DOCUMENT_LOGICAL_NAMESPACE,
            &document_id,
            transaction.owner_user_id(),
            MAX_KNOWLEDGE_DOCUMENT_BYTES,
        )?
        else {
            return Err(invalid_data("knowledge document catalog row is missing"));
        };
        records.push(
            serde_json::from_slice(&raw)
                .map_err(|_| invalid_data("knowledge document record is malformed"))?,
        );
    }
    Ok(records)
}


pub(super) fn scoped_document_ids(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
) -> io::Result<HashSet<String>> {
    let records = list_document_records(database, transaction)?;
    Ok(records
        .into_iter()
        .filter(|record| is_scoped(&record.scope))
        .map(|record| record.id)
        .collect())
}


pub(super) fn list_document_assets(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    document_id: &str,
) -> io::Result<Vec<AssetRecord>> {
    let prefix = document_raw(document_id)?;
    let rows = scan_prefix(
        database,
        transaction,
        KNOWLEDGE_ASSET_ORDINAL_INDEX_NAMESPACE,
        &prefix,
        MAX_KNOWLEDGE_ASSETS_PER_DOCUMENT,
    )?;
    let mut assets = Vec::with_capacity(rows.len());
    for (_, asset_id) in rows {
        let asset_id = String::from_utf8(asset_id)
            .map_err(|_| invalid_data("knowledge asset ordinal index is not UTF-8"))?;
        let record = read_asset_record(database, transaction, &asset_id)?.ok_or_else(|| {
            invalid_data("knowledge asset ordinal index references a missing asset")
        })?;
        if record.document_id != document_id {
            return Err(invalid_data(
                "knowledge asset ordinal index references a foreign asset",
            ));
        }
        assets.push(record);
    }
    Ok(assets)
}


pub(super) fn scan_owner_assets(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
) -> io::Result<Vec<AssetRecord>> {
    let rows = scan_prefix(
        database,
        transaction,
        KNOWLEDGE_ASSET_DOCUMENT_NAMESPACE,
        b"",
        MAX_KNOWLEDGE_OWNER_ASSET_ROWS,
    )?;
    let mut assets = Vec::with_capacity(rows.len());
    for (key, _) in rows {
        let asset_id = read_text(key.key_bytes())
            .map(|(asset_id, _)| asset_id)
            .map_err(|_| invalid_data("knowledge asset key is malformed"))?;
        let Some(raw) = versioned_document::get_value_with_blob_owner_bounded(
            database,
            transaction,
            &key,
            ASSET_LOGICAL_NAMESPACE,
            &asset_id,
            transaction.owner_user_id(),
            MAX_KNOWLEDGE_ASSET_DOCUMENT_BYTES,
        )?
        else {
            return Err(invalid_data("knowledge asset catalog row is missing"));
        };
        assets.push(
            serde_json::from_slice(&raw)
                .map_err(|_| invalid_data("knowledge asset record is malformed"))?,
        );
    }
    Ok(assets)
}


#[derive(Default)]
pub(super) struct AssetCounts {
    pub(super) total: u64,
    pub(super) pending: u64,
    pub(super) issues: u64,
}


pub(super) fn counts_by_document(assets: &[AssetRecord]) -> HashMap<String, AssetCounts> {
    let mut counts: HashMap<String, AssetCounts> = HashMap::new();
    for asset in assets {
        let entry = counts
            .entry(asset.document_id.clone())
            .or_insert(AssetCounts {
                total: 0,
                pending: 0,
                issues: 0,
            });
        entry.total += 1;
        if in_queue_class(&asset.enrichment_status) {
            entry.pending += 1;
        }
        if in_issue_class(&asset.enrichment_status) {
            entry.issues += 1;
        }
    }
    counts
}


pub(super) fn document_asset_counts(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    document_id: &str,
) -> io::Result<AssetCounts> {
    let assets = list_document_assets(database, transaction, document_id)?;
    let mut counts = AssetCounts {
        total: 0,
        pending: 0,
        issues: 0,
    };
    for asset in &assets {
        counts.total += 1;
        if in_queue_class(&asset.enrichment_status) {
            counts.pending += 1;
        }
        if in_issue_class(&asset.enrichment_status) {
            counts.issues += 1;
        }
    }
    Ok(counts)
}


// ---------------------------------------------------------------------------
// JSON projections (legacy row shapes).
// ---------------------------------------------------------------------------

pub(super) fn metadata_json(record: &DocumentRecord, counts: &AssetCounts) -> Value {
    json!({
        "id": record.id,
        "sha256": record.sha256,
        "name": record.name,
        "stored_name": record.stored_name,
        "kind": record.kind,
        "size_bytes": record.size_bytes,
        "method": record.method,
        "warnings_json": record.warnings_json,
        "text_chars": record.text_chars,
        "chunk_count": record.chunk_count,
        "pages": record.pages,
        "scope": record.scope,
        "media_metadata_json": record.media_metadata_json,
        "created_at": record.created_at,
        "updated_at": record.updated_at,
        "asset_count": counts.total,
        "pending_asset_count": counts.pending,
        "asset_issue_count": counts.issues,
    })
}


pub(super) fn asset_json(record: &AssetRecord) -> Value {
    json!({
        "id": record.id,
        "ordinal": record.ordinal,
        "kind": record.kind,
        "stored_name": record.stored_name,
        "mime_type": record.mime_type,
        "sha256": record.sha256,
        "size_bytes": record.size_bytes,
        "width": record.width,
        "height": record.height,
        "page": record.page,
        "pages_json": record.pages_json,
        "bbox_json": record.bbox_json,
        "caption": record.caption,
        "ocr_text": record.ocr_text,
        "description": record.description,
        "enrichment_status": record.enrichment_status,
        "enrichment_model": record.enrichment_model,
        "enrichment_error": record.enrichment_error,
        "metadata_json": record.metadata_json,
        "created_at": record.created_at,
        "updated_at": record.updated_at,
    })
}


pub(super) fn asset_projection_json(record: &AssetRecord, document_name: &str) -> Value {
    json!({
        "id": record.id,
        "ordinal": record.ordinal,
        "kind": record.kind,
        "stored_name": record.stored_name,
        "mime_type": record.mime_type,
        "sha256": record.sha256,
        "size_bytes": record.size_bytes,
        "width": record.width,
        "height": record.height,
        "page": record.page,
        "pages_json": record.pages_json,
        "bbox_json": record.bbox_json,
        "caption": record.caption,
        "ocr_text": record.ocr_text,
        "description": record.description,
        "enrichment_status": record.enrichment_status,
        "enrichment_model": record.enrichment_model,
        "enrichment_error": record.enrichment_error,
        "metadata_json": record.metadata_json,
        "created_at": record.created_at,
        "updated_at": record.updated_at,
        "document_id": record.document_id,
        "document_name": document_name,
    })
}


pub(super) fn chunk_json(record: &ChunkRecord, refs: &[ValidatedAssetRef]) -> Value {
    json!({
        "ordinal": record.ordinal,
        "section": record.section,
        "location": record.location,
        "content": record.content,
        "search_text": record.search_text,
        "assets": refs.iter().map(|reference| json!({
            "id": reference.id,
            "relation": reference.relation,
        })).collect::<Vec<_>>(),
    })
}


pub(super) fn settings_json(record: Option<&SettingsRecord>) -> Value {
    json!({
        "enabled": record.is_some_and(|settings| settings.enabled),
        "visual_enrichment": record.is_some_and(|settings| settings.visual_enrichment),
    })
}


pub(super) fn encode_response(value: &Value) -> io::Result<Vec<u8>> {
    serde_json::to_vec(value).map_err(|_| invalid_data("knowledge response cannot be encoded"))
}


pub(super) fn load_metadata(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    document_id: &str,
) -> io::Result<Option<Value>> {
    let Some(record) = read_document_record(database, transaction, document_id)? else {
        return Ok(None);
    };
    let counts = document_asset_counts(database, transaction, document_id)?;
    Ok(Some(metadata_json(&record, &counts)))
}


pub(super) fn list_chunk_refs(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    document_id: &str,
    chunk_ordinal: u64,
) -> io::Result<Vec<ValidatedAssetRef>> {
    let mut prefix = document_raw(document_id)?;
    prefix.extend_from_slice(
        &u32::try_from(chunk_ordinal)
            .map_err(|_| invalid_input("knowledge chunk ordinal exceeds its encoded bound"))?
            .to_be_bytes(),
    );
    let rows = scan_prefix(
        database,
        transaction,
        KNOWLEDGE_CHUNK_ASSET_LINK_NAMESPACE,
        &prefix,
        MAX_KNOWLEDGE_SEARCH_POSTINGS_SCAN,
    )?;
    let mut refs = Vec::with_capacity(rows.len());
    for (_, value) in rows {
        let (asset_id, consumed) = read_text(&value)?;
        let relation = String::from_utf8(value[consumed..].to_vec())
            .map_err(|_| invalid_data("knowledge asset link relation is not UTF-8"))?;
        refs.push(ValidatedAssetRef {
            id: asset_id,
            relation,
        });
    }
    Ok(refs)
}


pub(super) fn digest_index_insert(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    digest: &str,
    sequence: u64,
    document_id: &str,
) -> io::Result<()> {
    let key = owner_key(
        transaction,
        KNOWLEDGE_DIGEST_INDEX_NAMESPACE,
        digest.as_bytes(),
    )?;
    let mut entries = match database.entity_get(transaction, &key)? {
        None => Vec::new(),
        Some(raw) => decode_digest_index(&raw)?,
    };
    let position = entries
        .binary_search_by_key(&sequence, |(sequence, _)| *sequence)
        .unwrap_or_else(|position| position);
    entries.insert(position, (sequence, document_id.to_owned()));
    database.entity_put(transaction, key, encode_digest_index(&entries)?)
}


pub(super) fn digest_index_remove(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    digest: &str,
    document_id: &str,
) -> io::Result<()> {
    let key = owner_key(
        transaction,
        KNOWLEDGE_DIGEST_INDEX_NAMESPACE,
        digest.as_bytes(),
    )?;
    let Some(raw) = database.entity_get(transaction, &key)? else {
        return Err(invalid_data("knowledge digest index entry is missing"));
    };
    let mut entries = decode_digest_index(&raw)?;
    let before = entries.len();
    entries.retain(|(_, id)| id != document_id);
    if entries.len() == before {
        return Err(invalid_data("knowledge digest index entry is missing"));
    }
    if entries.is_empty() {
        database.entity_delete(transaction, key)
    } else {
        database.entity_put(transaction, key, encode_digest_index(&entries)?)
    }
}


pub(super) fn decode_digest_index(raw: &[u8]) -> io::Result<Vec<(u64, String)>> {
    let mut entries = Vec::new();
    let mut cursor = 0_usize;
    while cursor < raw.len() {
        if raw.len() < cursor + 8 {
            return Err(invalid_data("knowledge digest index is malformed"));
        }
        let sequence =
            u64::from_be_bytes(raw[cursor..cursor + 8].try_into().expect("length checked"));
        let (document_id, consumed) = read_text(&raw[cursor + 8..])?;
        entries.push((sequence, document_id));
        cursor += 8 + consumed;
    }
    Ok(entries)
}


pub(super) fn encode_digest_index(entries: &[(u64, String)]) -> io::Result<Vec<u8>> {
    let mut raw = Vec::new();
    for (sequence, document_id) in entries {
        raw.extend_from_slice(&sequence.to_be_bytes());
        push_text(&mut raw, document_id)?;
    }
    Ok(raw)
}
