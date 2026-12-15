use super::{
    adjust_owner_index, asset_entity_key, asset_raw, digest_index_insert, digest_index_remove,
    document_chunk_logical_key, document_entity_key, document_raw, in_queue_class, invalid_data,
    is_scoped, link_raw, ordinal_raw, owner_key, parse_chunk_key, push_text, queue_delete,
    queue_insert, reverse_raw, scan_prefix, term_raw, write_asset_record, write_chunk_record,
    write_document_record, AssetRecord, ChunkRecord, DocumentRecord, ValidatedDocument,
    ASSET_LOGICAL_NAMESPACE, CHUNK_LOGICAL_NAMESPACE, DOCUMENT_LOGICAL_NAMESPACE,
};
use crate::authority::AuthorityDatabase;
use crate::authority::AuthorityTransaction;
use crate::generated_tofudb_ir::KNOWLEDGE_ASSET_CHUNK_REVERSE_NAMESPACE;
use crate::generated_tofudb_ir::KNOWLEDGE_ASSET_ORDINAL_INDEX_NAMESPACE;
use crate::generated_tofudb_ir::KNOWLEDGE_CHUNK_ASSET_LINK_NAMESPACE;
use crate::generated_tofudb_ir::KNOWLEDGE_CHUNK_DOCUMENT_NAMESPACE;
use crate::generated_tofudb_ir::KNOWLEDGE_TERM_NAMESPACE;
use crate::generated_tofudb_ir::MAX_KNOWLEDGE_CHUNKS_PER_DOCUMENT;
use crate::generated_tofudb_ir::MAX_KNOWLEDGE_CHUNK_DOCUMENT_BYTES;
use crate::generated_tofudb_ir::MAX_KNOWLEDGE_SEARCH_POSTINGS_SCAN;
use crate::versioned_document;
use std::io;

// ---------------------------------------------------------------------------
// Document lifecycle: shared insert/cascade used by create/replace/delete.
// ---------------------------------------------------------------------------

pub(super) fn insert_document(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    document: &ValidatedDocument,
    sequence: u64,
    now_unix_ms: u64,
) -> io::Result<()> {
    let document_record = DocumentRecord {
        id: document.id.clone(),
        sha256: document.sha256.clone(),
        name: document.name.clone(),
        stored_name: document.stored_name.clone(),
        kind: document.kind.clone(),
        size_bytes: document.size_bytes,
        method: document.method.clone(),
        warnings_json: document.warnings_json.clone(),
        text_chars: document.text_chars,
        chunk_count: document.chunk_count,
        pages: document.pages,
        scope: document.scope.clone(),
        media_metadata_json: document.media_metadata_json.clone(),
        created_at: document.created_at,
        updated_at: document.updated_at,
        sequence,
    };
    write_document_record(database, transaction, &document_record, now_unix_ms)?;

    let mut queue_contribution = 0_i64;
    for (ordinal, asset) in document.assets.iter().enumerate() {
        let record = AssetRecord {
            id: asset.id.clone(),
            document_id: document.id.clone(),
            ordinal: ordinal as u64,
            kind: asset.kind.clone(),
            stored_name: asset.stored_name.clone(),
            mime_type: asset.mime_type.clone(),
            sha256: asset.sha256.clone(),
            size_bytes: asset.size_bytes,
            width: asset.width,
            height: asset.height,
            page: asset.page,
            pages_json: asset.pages_json.clone(),
            bbox_json: asset.bbox_json.clone(),
            caption: asset.caption.clone(),
            ocr_text: asset.ocr_text.clone(),
            description: asset.description.clone(),
            enrichment_status: asset.enrichment_status.clone(),
            enrichment_model: asset.enrichment_model.clone(),
            enrichment_error: asset.enrichment_error.clone(),
            metadata_json: asset.metadata_json.clone(),
            created_at: asset.created_at,
            updated_at: asset.updated_at,
        };
        write_asset_record(database, transaction, &record, now_unix_ms)?;
        database.entity_put(
            transaction,
            owner_key(
                transaction,
                KNOWLEDGE_ASSET_ORDINAL_INDEX_NAMESPACE,
                &ordinal_raw(&document.id, ordinal as u64)?,
            )?,
            asset.id.as_bytes().to_vec(),
        )?;
        if in_queue_class(&record.enrichment_status) {
            queue_insert(database, transaction, &record)?;
            if is_scoped(&document.scope) {
                queue_contribution += 1;
            }
        }
    }

    let mut hybrid_docs = Vec::with_capacity(document.chunks.len());
    let created_at_ms = (document.updated_at.max(0.0) * 1000.0) as u64;
    let doc_scoped = is_scoped(&document.scope);
    for (ordinal, chunk) in document.chunks.iter().enumerate() {
        let record = ChunkRecord {
            ordinal: ordinal as u64,
            section: chunk.section.clone(),
            location: chunk.location.clone(),
            content: chunk.content.clone(),
            search_text: chunk.search_text.clone(),
            terms: chunk.terms.clone(),
            embedding: chunk.embedding.clone(),
        };
        write_chunk_record(database, transaction, &document.id, &record, now_unix_ms)?;
        let hybrid_text = format!(
            "{}\n{}\n{}\n{}",
            document.name, chunk.section, chunk.content, chunk.search_text
        );
        if !hybrid_text.trim().is_empty() {
            hybrid_docs.push(tofu_harness_index::HybridDoc {
                id: crate::hybrid_index::knowledge_chunk_doc_id(&document.id, ordinal as u64),
                text: hybrid_text,
                embedding: chunk.embedding.clone(),
                namespace: document.scope.clone(),
                metadata: serde_json::json!({
                    "document_id": document.id,
                    "ordinal": ordinal as u64,
                    "scoped": doc_scoped,
                }),
                created_at_ms,
            });
        }
        for (reference_ordinal, reference) in chunk.refs.iter().enumerate() {
            let mut value = Vec::with_capacity(reference.id.len() + reference.relation.len() + 2);
            push_text(&mut value, &reference.id)?;
            value.extend_from_slice(reference.relation.as_bytes());
            database.entity_put(
                transaction,
                owner_key(
                    transaction,
                    KNOWLEDGE_CHUNK_ASSET_LINK_NAMESPACE,
                    &link_raw(
                        &document.id,
                        ordinal as u64,
                        reference_ordinal as u64,
                        &reference.id,
                    )?,
                )?,
                value,
            )?;
            database.entity_put(
                transaction,
                owner_key(
                    transaction,
                    KNOWLEDGE_ASSET_CHUNK_REVERSE_NAMESPACE,
                    &reverse_raw(&reference.id, &document.id, ordinal as u64)?,
                )?,
                Vec::new(),
            )?;
        }
        for term in &chunk.terms {
            let mut value = Vec::with_capacity(document.id.len() + 6);
            push_text(&mut value, &document.id)?;
            value.extend_from_slice(&(ordinal as u32).to_be_bytes());
            database.entity_put(
                transaction,
                owner_key(
                    transaction,
                    KNOWLEDGE_TERM_NAMESPACE,
                    &term_raw(term, &document.id, ordinal as u64)?,
                )?,
                value,
            )?;
        }
    }

    crate::hybrid_index::sync_knowledge_chunks_upsert(
        database,
        transaction,
        transaction.owner_user_id(),
        &hybrid_docs,
    )?;

    digest_index_insert(
        database,
        transaction,
        &document.sha256,
        sequence,
        &document.id,
    )?;
    adjust_owner_index(database, transaction, queue_contribution)?;
    Ok(())
}

pub(super) fn cascade_delete_document(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    document: &DocumentRecord,
    assets: &[AssetRecord],
) -> io::Result<()> {
    let mut queue_delta = 0_i64;
    for asset in assets {
        if in_queue_class(&asset.enrichment_status) {
            queue_delete(database, transaction, asset)?;
            if is_scoped(&document.scope) {
                queue_delta -= 1;
            }
        }
        // Reverse links for this asset.
        let reverse_prefix = asset_raw(&asset.id)?;
        let reverse_rows = scan_prefix(
            database,
            transaction,
            KNOWLEDGE_ASSET_CHUNK_REVERSE_NAMESPACE,
            &reverse_prefix,
            MAX_KNOWLEDGE_SEARCH_POSTINGS_SCAN,
        )?;
        for (key, _) in reverse_rows {
            database.entity_delete(transaction, key)?;
        }
        database.entity_delete(
            transaction,
            owner_key(
                transaction,
                KNOWLEDGE_ASSET_ORDINAL_INDEX_NAMESPACE,
                &ordinal_raw(&document.id, asset.ordinal)?,
            )?,
        )?;
        versioned_document::delete(
            database,
            transaction,
            asset_entity_key(transaction, &asset.id)?,
            ASSET_LOGICAL_NAMESPACE,
            &asset.id,
            None,
        )?;
    }
    // Chunks and their postings.
    let chunk_prefix = document_raw(&document.id)?;
    let chunk_rows = scan_prefix(
        database,
        transaction,
        KNOWLEDGE_CHUNK_DOCUMENT_NAMESPACE,
        &chunk_prefix,
        MAX_KNOWLEDGE_CHUNKS_PER_DOCUMENT,
    )?;
    let mut deleted_ordinals = Vec::with_capacity(chunk_rows.len());
    for (chunk_key, _) in chunk_rows {
        let (chunk_document_id, chunk_ordinal) = parse_chunk_key(chunk_key.key_bytes())?;
        deleted_ordinals.push(chunk_ordinal);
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
            return Err(invalid_data(
                "knowledge chunk row is missing during cascade",
            ));
        };
        let chunk: ChunkRecord = serde_json::from_slice(&raw)
            .map_err(|_| invalid_data("knowledge chunk record is malformed"))?;
        for term in &chunk.terms {
            database.entity_delete(
                transaction,
                owner_key(
                    transaction,
                    KNOWLEDGE_TERM_NAMESPACE,
                    &term_raw(term, &document.id, chunk.ordinal)?,
                )?,
            )?;
        }
        versioned_document::delete(
            database,
            transaction,
            chunk_key,
            CHUNK_LOGICAL_NAMESPACE,
            &document_chunk_logical_key(&document.id, chunk.ordinal),
            None,
        )?;
    }
    crate::hybrid_index::sync_knowledge_chunks_delete(
        database,
        transaction,
        transaction.owner_user_id(),
        &document.id,
        &deleted_ordinals,
    )?;
    // Forward links for the whole document.
    let link_rows = scan_prefix(
        database,
        transaction,
        KNOWLEDGE_CHUNK_ASSET_LINK_NAMESPACE,
        &chunk_prefix,
        MAX_KNOWLEDGE_SEARCH_POSTINGS_SCAN,
    )?;
    for (key, _) in link_rows {
        database.entity_delete(transaction, key)?;
    }
    digest_index_remove(database, transaction, &document.sha256, &document.id)?;
    versioned_document::delete(
        database,
        transaction,
        document_entity_key(transaction, &document.id)?,
        DOCUMENT_LOGICAL_NAMESPACE,
        &document.id,
        None,
    )?;
    adjust_owner_index(database, transaction, queue_delta)?;
    Ok(())
}
