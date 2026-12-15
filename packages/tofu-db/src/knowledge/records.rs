use super::{
    asset_entity_key, chunk_entity_key, document_chunk_logical_key, document_entity_key,
    invalid_data, invalid_input, is_python_whitespace, owner_key, python_casefold,
    ASSET_LOGICAL_NAMESPACE, CHUNK_LOGICAL_NAMESPACE, DOCUMENT_LOGICAL_NAMESPACE, DOCUMENT_SCOPES,
    ENRICHMENT_STATUSES, SETTINGS_KEY,
};
use crate::authority::AuthorityDatabase;
use crate::authority::AuthorityTransaction;
use crate::generated_tofudb_ir::KNOWLEDGE_SETTINGS_NAMESPACE;
use crate::generated_tofudb_ir::MAX_KNOWLEDGE_ASSETS_PER_DOCUMENT;
use crate::generated_tofudb_ir::MAX_KNOWLEDGE_ASSET_DOCUMENT_BYTES;
use crate::generated_tofudb_ir::MAX_KNOWLEDGE_ASSET_ID_CHARACTERS;
use crate::generated_tofudb_ir::MAX_KNOWLEDGE_ASSET_KIND_CHARACTERS;
use crate::generated_tofudb_ir::MAX_KNOWLEDGE_ASSET_METADATA_CHARACTERS;
use crate::generated_tofudb_ir::MAX_KNOWLEDGE_ASSET_TEXT_CHARACTERS;
use crate::generated_tofudb_ir::MAX_KNOWLEDGE_CAPTION_CHARACTERS;
use crate::generated_tofudb_ir::MAX_KNOWLEDGE_CHUNKS_PER_DOCUMENT;
use crate::generated_tofudb_ir::MAX_KNOWLEDGE_CHUNK_CONTENT_CHARACTERS;
use crate::generated_tofudb_ir::MAX_KNOWLEDGE_CHUNK_DOCUMENT_BYTES;
use crate::generated_tofudb_ir::MAX_KNOWLEDGE_DOCUMENT_BYTES;
use crate::generated_tofudb_ir::MAX_KNOWLEDGE_DOCUMENT_ID_CHARACTERS;
use crate::generated_tofudb_ir::MAX_KNOWLEDGE_DOCUMENT_KIND_CHARACTERS;
use crate::generated_tofudb_ir::MAX_KNOWLEDGE_ENRICHMENT_ERROR_CHARACTERS;
use crate::generated_tofudb_ir::MAX_KNOWLEDGE_ENRICHMENT_MODEL_CHARACTERS;
use crate::generated_tofudb_ir::MAX_KNOWLEDGE_JSON_ARRAY_CHARACTERS;
use crate::generated_tofudb_ir::MAX_KNOWLEDGE_LOCATION_CHARACTERS;
use crate::generated_tofudb_ir::MAX_KNOWLEDGE_MEDIA_METADATA_CHARACTERS;
use crate::generated_tofudb_ir::MAX_KNOWLEDGE_METHOD_CHARACTERS;
use crate::generated_tofudb_ir::MAX_KNOWLEDGE_MIME_TYPE_CHARACTERS;
use crate::generated_tofudb_ir::MAX_KNOWLEDGE_NAME_CHARACTERS;
use crate::generated_tofudb_ir::MAX_KNOWLEDGE_RELATION_CHARACTERS;
use crate::generated_tofudb_ir::MAX_KNOWLEDGE_SCOPE_CHARACTERS;
use crate::generated_tofudb_ir::MAX_KNOWLEDGE_SEARCH_TEXT_CHARACTERS;
use crate::generated_tofudb_ir::MAX_KNOWLEDGE_SECTION_CHARACTERS;
use crate::generated_tofudb_ir::MAX_KNOWLEDGE_STATUS_CHARACTERS;
use crate::generated_tofudb_ir::MAX_KNOWLEDGE_STORED_NAME_CHARACTERS;
use crate::generated_tofudb_ir::MAX_KNOWLEDGE_TERM_CHARACTERS;
use crate::versioned_document;
use crate::versioned_document::PutRequest;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use std::collections::HashSet;
use std::io;

// ---------------------------------------------------------------------------
// Stored records.
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct DocumentRecord {
    pub(super) id: String,
    pub(super) sha256: String,
    pub(super) name: String,
    pub(super) stored_name: String,
    pub(super) kind: String,
    pub(super) size_bytes: u64,
    pub(super) method: String,
    pub(super) warnings_json: String,
    pub(super) text_chars: u64,
    pub(super) chunk_count: u64,
    pub(super) pages: u64,
    pub(super) scope: String,
    pub(super) media_metadata_json: String,
    pub(super) created_at: f64,
    pub(super) updated_at: f64,
    pub(super) sequence: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct AssetRecord {
    pub(super) id: String,
    pub(super) document_id: String,
    pub(super) ordinal: u64,
    pub(super) kind: String,
    pub(super) stored_name: String,
    pub(super) mime_type: String,
    pub(super) sha256: String,
    pub(super) size_bytes: u64,
    pub(super) width: u64,
    pub(super) height: u64,
    pub(super) page: u64,
    pub(super) pages_json: String,
    pub(super) bbox_json: String,
    pub(super) caption: String,
    pub(super) ocr_text: String,
    pub(super) description: String,
    pub(super) enrichment_status: String,
    pub(super) enrichment_model: String,
    pub(super) enrichment_error: String,
    pub(super) metadata_json: String,
    pub(super) created_at: f64,
    pub(super) updated_at: f64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct ChunkRecord {
    pub(super) ordinal: u64,
    pub(super) section: String,
    pub(super) location: String,
    pub(super) content: String,
    pub(super) search_text: String,
    pub(super) terms: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) embedding: Option<Vec<f32>>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
pub(super) struct SettingsRecord {
    pub(super) enabled: bool,
    pub(super) visual_enrichment: bool,
    pub(super) updated_at: f64,
}

// ---------------------------------------------------------------------------
// Compile-facing validated payloads: a structural port of legacy
// `_validated_document`. Validation is shared by compile and by
// `KnowledgeRequest::validate` so execution only sees proven shapes.
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub(crate) struct ValidatedAssetRef {
    pub(crate) id: String,
    pub(crate) relation: String,
}

#[derive(Clone, Debug)]
pub(crate) struct ValidatedChunk {
    pub(crate) section: String,
    pub(crate) location: String,
    pub(crate) content: String,
    pub(crate) search_text: String,
    pub(crate) refs: Vec<ValidatedAssetRef>,
    pub(crate) terms: Vec<String>,
    pub(crate) embedding: Option<Vec<f32>>,
}

#[derive(Clone, Debug)]
pub(crate) struct ValidatedAsset {
    pub(crate) id: String,
    pub(crate) kind: String,
    pub(crate) stored_name: String,
    pub(crate) mime_type: String,
    pub(crate) sha256: String,
    pub(crate) size_bytes: u64,
    pub(crate) width: u64,
    pub(crate) height: u64,
    pub(crate) page: u64,
    pub(crate) pages_json: String,
    pub(crate) bbox_json: String,
    pub(crate) caption: String,
    pub(crate) ocr_text: String,
    pub(crate) description: String,
    pub(crate) enrichment_status: String,
    pub(crate) enrichment_model: String,
    pub(crate) enrichment_error: String,
    pub(crate) metadata_json: String,
    pub(crate) created_at: f64,
    pub(crate) updated_at: f64,
}

#[derive(Clone, Debug)]
pub struct ValidatedDocument {
    pub(crate) id: String,
    pub(crate) sha256: String,
    pub(crate) name: String,
    pub(crate) stored_name: String,
    pub(crate) kind: String,
    pub(crate) size_bytes: u64,
    pub(crate) method: String,
    pub(crate) warnings_json: String,
    pub(crate) text_chars: u64,
    pub(crate) chunk_count: u64,
    pub(crate) pages: u64,
    pub(crate) scope: String,
    pub(crate) media_metadata_json: String,
    pub(crate) created_at: f64,
    pub(crate) updated_at: f64,
    pub(crate) chunks: Vec<ValidatedChunk>,
    pub(crate) assets: Vec<ValidatedAsset>,
}

fn nested_text(
    row: &serde_json::Map<String, Value>,
    key: &str,
    maximum: usize,
    default: Option<&str>,
) -> io::Result<String> {
    let value = match row.get(key) {
        None => match default {
            Some(default) => return Ok(default.to_owned()),
            None => return Err(invalid_input("knowledge field is missing")),
        },
        Some(value) => value,
    };
    let text = value
        .as_str()
        .ok_or_else(|| invalid_input("knowledge field is not text"))?;
    if default.is_none() && text.is_empty() {
        return Err(invalid_input("knowledge field is empty"));
    }
    if text.chars().count() > maximum {
        return Err(invalid_input("knowledge field exceeds its character bound"));
    }
    Ok(text.to_owned())
}

fn nested_integer(
    row: &serde_json::Map<String, Value>,
    key: &str,
    default: Option<u64>,
) -> io::Result<u64> {
    match row.get(key) {
        None => default.ok_or_else(|| invalid_input("knowledge integer field is missing")),
        Some(value) => value
            .as_u64()
            .ok_or_else(|| invalid_input("knowledge integer field is invalid")),
    }
}

fn nested_number(row: &serde_json::Map<String, Value>, key: &str) -> io::Result<f64> {
    let value = row
        .get(key)
        .and_then(Value::as_f64)
        .ok_or_else(|| invalid_input("knowledge number field is invalid"))?;
    if !value.is_finite() || value < 0.0 {
        return Err(invalid_input("knowledge number field is invalid"));
    }
    // Normalize -0.0 so index bit order and SQLite's numeric equality agree.
    Ok(if value == 0.0 { 0.0 } else { value })
}

fn json_array_text(
    row: &serde_json::Map<String, Value>,
    key: &str,
    default: &str,
) -> io::Result<String> {
    let value = nested_text(row, key, MAX_KNOWLEDGE_JSON_ARRAY_CHARACTERS, Some(default))?;
    match serde_json::from_str::<Value>(&value) {
        Ok(decoded) if decoded.is_array() => Ok(value),
        _ => Err(invalid_input("knowledge JSON field is not an array")),
    }
}

fn json_object_text(
    row: &serde_json::Map<String, Value>,
    key: &str,
    default: &str,
    maximum: usize,
) -> io::Result<String> {
    let value = nested_text(row, key, maximum, Some(default))?;
    match serde_json::from_str::<Value>(&value) {
        Ok(decoded) if decoded.is_object() => Ok(value),
        _ => Err(invalid_input("knowledge JSON field is not an object")),
    }
}

fn safe_stored_name(row: &serde_json::Map<String, Value>) -> io::Result<String> {
    let value = nested_text(
        row,
        "stored_name",
        MAX_KNOWLEDGE_STORED_NAME_CHARACTERS,
        None,
    )?;
    if value.contains('/') || value.contains('\\') || value == "." || value == ".." {
        return Err(invalid_input("knowledge stored_name is unsafe"));
    }
    Ok(value)
}

pub(super) fn sha256_digest(text: String) -> io::Result<String> {
    let digest = text.to_lowercase();
    if digest.len() == 64
        && digest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        Ok(digest)
    } else {
        Err(invalid_input(
            "knowledge sha256 is not a lowercase hex digest",
        ))
    }
}

pub(super) fn search_terms(search_text: &str) -> io::Result<Vec<String>> {
    let mut terms = Vec::new();
    let mut seen = HashSet::new();
    for raw_term in search_text.split(is_python_whitespace) {
        if raw_term.is_empty() {
            continue;
        }
        let term = python_casefold(raw_term);
        if term.is_empty() || term.chars().count() > MAX_KNOWLEDGE_TERM_CHARACTERS {
            return Err(invalid_input("knowledge search term is invalid"));
        }
        if seen.insert(term.clone()) {
            terms.push(term);
        }
    }
    Ok(terms)
}

pub(crate) fn validate_document(source: &Value) -> io::Result<ValidatedDocument> {
    let source = source
        .as_object()
        .ok_or_else(|| invalid_input("knowledge document is not an object"))?;
    let document_id = nested_text(source, "id", MAX_KNOWLEDGE_DOCUMENT_ID_CHARACTERS, None)?;
    let digest = sha256_digest(nested_text(source, "sha256", 64, None)?)?;
    let raw_chunks = source
        .get("chunks")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid_input("knowledge chunks must be an array"))?;
    let raw_assets = source
        .get("assets")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid_input("knowledge assets must be an array"))?;
    if raw_chunks.len() > MAX_KNOWLEDGE_CHUNKS_PER_DOCUMENT {
        return Err(crate::resource_exhaustion::domain_bound(
            "knowledge document exceeds its chunk row bound",
        ));
    }
    if raw_assets.len() > MAX_KNOWLEDGE_ASSETS_PER_DOCUMENT {
        return Err(crate::resource_exhaustion::domain_bound(
            "knowledge document exceeds its asset row bound",
        ));
    }

    let mut assets = Vec::with_capacity(raw_assets.len());
    let mut asset_ids = HashSet::with_capacity(raw_assets.len());
    for (expected_ordinal, raw_asset) in raw_assets.iter().enumerate() {
        let raw_asset = raw_asset
            .as_object()
            .ok_or_else(|| invalid_input("knowledge asset is not an object"))?;
        let asset_id = nested_text(raw_asset, "id", MAX_KNOWLEDGE_ASSET_ID_CHARACTERS, None)?;
        if !asset_ids.insert(asset_id.clone()) {
            return Err(invalid_input("knowledge asset id is duplicated"));
        }
        let ordinal = nested_integer(raw_asset, "ordinal", None)?;
        if ordinal != expected_ordinal as u64 {
            return Err(invalid_input("knowledge asset ordinals must be contiguous"));
        }
        let status = nested_text(
            raw_asset,
            "enrichment_status",
            MAX_KNOWLEDGE_STATUS_CHARACTERS,
            Some("not_requested"),
        )?;
        if !ENRICHMENT_STATUSES.contains(&status.as_str()) {
            return Err(invalid_input("knowledge enrichment status is invalid"));
        }
        let asset_digest = sha256_digest(nested_text(raw_asset, "sha256", 64, None)?)?;
        assets.push(ValidatedAsset {
            id: asset_id,
            kind: nested_text(raw_asset, "kind", MAX_KNOWLEDGE_ASSET_KIND_CHARACTERS, None)?,
            stored_name: safe_stored_name(raw_asset)?,
            mime_type: nested_text(
                raw_asset,
                "mime_type",
                MAX_KNOWLEDGE_MIME_TYPE_CHARACTERS,
                None,
            )?,
            sha256: asset_digest,
            size_bytes: nested_integer(raw_asset, "size_bytes", None)?,
            width: nested_integer(raw_asset, "width", Some(0))?,
            height: nested_integer(raw_asset, "height", Some(0))?,
            page: nested_integer(raw_asset, "page", Some(0))?,
            pages_json: json_array_text(raw_asset, "pages_json", "[]")?,
            bbox_json: json_array_text(raw_asset, "bbox_json", "[]")?,
            caption: nested_text(
                raw_asset,
                "caption",
                MAX_KNOWLEDGE_CAPTION_CHARACTERS,
                Some(""),
            )?,
            ocr_text: nested_text(
                raw_asset,
                "ocr_text",
                MAX_KNOWLEDGE_ASSET_TEXT_CHARACTERS,
                Some(""),
            )?,
            description: nested_text(
                raw_asset,
                "description",
                MAX_KNOWLEDGE_ASSET_TEXT_CHARACTERS,
                Some(""),
            )?,
            enrichment_status: status,
            enrichment_model: nested_text(
                raw_asset,
                "enrichment_model",
                MAX_KNOWLEDGE_ENRICHMENT_MODEL_CHARACTERS,
                Some(""),
            )?,
            enrichment_error: nested_text(
                raw_asset,
                "enrichment_error",
                MAX_KNOWLEDGE_ENRICHMENT_ERROR_CHARACTERS,
                Some(""),
            )?,
            metadata_json: json_object_text(
                raw_asset,
                "metadata_json",
                "{}",
                MAX_KNOWLEDGE_ASSET_METADATA_CHARACTERS,
            )?,
            created_at: nested_number(raw_asset, "created_at")?,
            updated_at: nested_number(raw_asset, "updated_at")?,
        });
    }

    let mut chunks = Vec::with_capacity(raw_chunks.len());
    for (expected_ordinal, raw_chunk) in raw_chunks.iter().enumerate() {
        let raw_chunk = raw_chunk
            .as_object()
            .ok_or_else(|| invalid_input("knowledge chunk is not an object"))?;
        let ordinal = nested_integer(raw_chunk, "ordinal", None)?;
        if ordinal != expected_ordinal as u64 {
            return Err(invalid_input("knowledge chunk ordinals must be contiguous"));
        }
        let raw_refs = match raw_chunk.get("assets") {
            None => &Vec::new(),
            Some(value) => value
                .as_array()
                .ok_or_else(|| invalid_input("knowledge chunk assets must be an array"))?,
        };
        let mut references = Vec::with_capacity(raw_refs.len());
        let mut seen_references = HashSet::with_capacity(raw_refs.len());
        for raw_reference in raw_refs {
            let raw_reference = raw_reference
                .as_object()
                .ok_or_else(|| invalid_input("knowledge asset reference is not an object"))?;
            let asset_id =
                nested_text(raw_reference, "id", MAX_KNOWLEDGE_ASSET_ID_CHARACTERS, None)?;
            let relation = nested_text(
                raw_reference,
                "relation",
                MAX_KNOWLEDGE_RELATION_CHARACTERS,
                Some("evidence"),
            )?;
            if !asset_ids.contains(&asset_id) {
                return Err(invalid_input("knowledge chunk references an unknown asset"));
            }
            if !seen_references.insert((asset_id.clone(), relation.clone())) {
                return Err(invalid_input("knowledge asset reference is duplicated"));
            }
            references.push(ValidatedAssetRef {
                id: asset_id,
                relation,
            });
        }
        let search_text = nested_text(
            raw_chunk,
            "search_text",
            MAX_KNOWLEDGE_SEARCH_TEXT_CHARACTERS,
            None,
        )?;
        let embedding = match raw_chunk.get("embedding") {
            None | Some(Value::Null) => None,
            Some(Value::Array(arr)) if arr.is_empty() => None,
            Some(Value::Array(arr)) if arr.len() <= 8192 => {
                let mut vec = Vec::with_capacity(arr.len());
                for item in arr {
                    let v = item
                        .as_f64()
                        .ok_or_else(|| invalid_input("knowledge chunk embedding is invalid"))?
                        as f32;
                    if !v.is_finite() {
                        return Err(invalid_input("knowledge chunk embedding is non-finite"));
                    }
                    vec.push(v);
                }
                Some(vec)
            }
            Some(_) => return Err(invalid_input("knowledge chunk embedding is invalid")),
        };
        chunks.push(ValidatedChunk {
            section: nested_text(
                raw_chunk,
                "section",
                MAX_KNOWLEDGE_SECTION_CHARACTERS,
                Some(""),
            )?,
            location: nested_text(
                raw_chunk,
                "location",
                MAX_KNOWLEDGE_LOCATION_CHARACTERS,
                Some(""),
            )?,
            content: nested_text(
                raw_chunk,
                "content",
                MAX_KNOWLEDGE_CHUNK_CONTENT_CHARACTERS,
                None,
            )?,
            terms: search_terms(&search_text)?,
            search_text,
            refs: references,
            embedding,
        });
    }

    let chunk_count = nested_integer(source, "chunk_count", None)?;
    if chunk_count != chunks.len() as u64 {
        return Err(invalid_input("knowledge chunk_count does not match chunks"));
    }
    let scope = nested_text(
        source,
        "scope",
        MAX_KNOWLEDGE_SCOPE_CHARACTERS,
        Some("library"),
    )?;
    if !DOCUMENT_SCOPES.contains(&scope.as_str()) {
        return Err(invalid_input("knowledge document scope is invalid"));
    }
    Ok(ValidatedDocument {
        id: document_id,
        sha256: digest,
        name: nested_text(source, "name", MAX_KNOWLEDGE_NAME_CHARACTERS, None)?,
        stored_name: safe_stored_name(source)?,
        kind: nested_text(source, "kind", MAX_KNOWLEDGE_DOCUMENT_KIND_CHARACTERS, None)?,
        size_bytes: nested_integer(source, "size_bytes", None)?,
        method: nested_text(source, "method", MAX_KNOWLEDGE_METHOD_CHARACTERS, None)?,
        warnings_json: json_array_text(source, "warnings_json", "[]")?,
        text_chars: nested_integer(source, "text_chars", None)?,
        chunk_count,
        pages: nested_integer(source, "pages", Some(0))?,
        scope,
        media_metadata_json: json_object_text(
            source,
            "media_metadata_json",
            "{}",
            MAX_KNOWLEDGE_MEDIA_METADATA_CHARACTERS,
        )?,
        created_at: nested_number(source, "created_at")?,
        updated_at: nested_number(source, "updated_at")?,
        chunks,
        assets,
    })
}

impl ValidatedDocument {
    pub(super) fn invariants_hold(&self) -> bool {
        !self.id.is_empty()
            && self.id.chars().count() <= MAX_KNOWLEDGE_DOCUMENT_ID_CHARACTERS
            && self.sha256.len() == 64
            && self.chunk_count == self.chunks.len() as u64
            && self.chunks.len() <= MAX_KNOWLEDGE_CHUNKS_PER_DOCUMENT
            && self.assets.len() <= MAX_KNOWLEDGE_ASSETS_PER_DOCUMENT
            && DOCUMENT_SCOPES.contains(&self.scope.as_str())
            && self
                .assets
                .iter()
                .all(|asset| ENRICHMENT_STATUSES.contains(&asset.enrichment_status.as_str()))
    }
}

// ---------------------------------------------------------------------------
// Record I/O.
// ---------------------------------------------------------------------------

pub(super) fn read_document_record(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    document_id: &str,
) -> io::Result<Option<DocumentRecord>> {
    let key = document_entity_key(transaction, document_id)?;
    let Some(raw) = versioned_document::get_value_with_blob_owner_bounded(
        database,
        transaction,
        &key,
        DOCUMENT_LOGICAL_NAMESPACE,
        document_id,
        transaction.owner_user_id(),
        MAX_KNOWLEDGE_DOCUMENT_BYTES,
    )?
    else {
        return Ok(None);
    };
    let record: DocumentRecord = serde_json::from_slice(&raw)
        .map_err(|_| invalid_data("knowledge document record is malformed"))?;
    if record.id != document_id {
        return Err(invalid_data("knowledge document record identity differs"));
    }
    Ok(Some(record))
}

pub(super) fn write_document_record(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    record: &DocumentRecord,
    updated_at_ms: u64,
) -> io::Result<()> {
    let value_json = serde_json::to_vec(record)
        .map_err(|_| invalid_data("knowledge document record cannot be encoded"))?;
    versioned_document::put_with_blob_owner_bounded(
        database,
        transaction,
        PutRequest {
            key: document_entity_key(transaction, &record.id)?,
            namespace: DOCUMENT_LOGICAL_NAMESPACE.to_owned(),
            logical_key: record.id.clone(),
            value_json,
            expected_version: None,
            updated_at_ms,
        },
        transaction.owner_user_id(),
        MAX_KNOWLEDGE_DOCUMENT_BYTES,
    )
    .map(|_| ())
}

pub(super) fn read_asset_record(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    asset_id: &str,
) -> io::Result<Option<AssetRecord>> {
    let key = asset_entity_key(transaction, asset_id)?;
    let Some(raw) = versioned_document::get_value_with_blob_owner_bounded(
        database,
        transaction,
        &key,
        ASSET_LOGICAL_NAMESPACE,
        asset_id,
        transaction.owner_user_id(),
        MAX_KNOWLEDGE_ASSET_DOCUMENT_BYTES,
    )?
    else {
        return Ok(None);
    };
    let record: AssetRecord = serde_json::from_slice(&raw)
        .map_err(|_| invalid_data("knowledge asset record is malformed"))?;
    if record.id != asset_id {
        return Err(invalid_data("knowledge asset record identity differs"));
    }
    Ok(Some(record))
}

pub(super) fn write_asset_record(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    record: &AssetRecord,
    updated_at_ms: u64,
) -> io::Result<()> {
    let value_json = serde_json::to_vec(record)
        .map_err(|_| invalid_data("knowledge asset record cannot be encoded"))?;
    versioned_document::put_with_blob_owner_bounded(
        database,
        transaction,
        PutRequest {
            key: asset_entity_key(transaction, &record.id)?,
            namespace: ASSET_LOGICAL_NAMESPACE.to_owned(),
            logical_key: record.id.clone(),
            value_json,
            expected_version: None,
            updated_at_ms,
        },
        transaction.owner_user_id(),
        MAX_KNOWLEDGE_ASSET_DOCUMENT_BYTES,
    )
    .map(|_| ())
}

pub(super) fn read_chunk_record(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    document_id: &str,
    ordinal: u64,
) -> io::Result<Option<ChunkRecord>> {
    let key = chunk_entity_key(transaction, document_id, ordinal)?;
    let Some(raw) = versioned_document::get_value_with_blob_owner_bounded(
        database,
        transaction,
        &key,
        CHUNK_LOGICAL_NAMESPACE,
        &document_chunk_logical_key(document_id, ordinal),
        transaction.owner_user_id(),
        MAX_KNOWLEDGE_CHUNK_DOCUMENT_BYTES,
    )?
    else {
        return Ok(None);
    };
    let record: ChunkRecord = serde_json::from_slice(&raw)
        .map_err(|_| invalid_data("knowledge chunk record is malformed"))?;
    if record.ordinal != ordinal {
        return Err(invalid_data("knowledge chunk record identity differs"));
    }
    Ok(Some(record))
}

pub(super) fn write_chunk_record(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    document_id: &str,
    record: &ChunkRecord,
    updated_at_ms: u64,
) -> io::Result<()> {
    let value_json = serde_json::to_vec(record)
        .map_err(|_| invalid_data("knowledge chunk record cannot be encoded"))?;
    versioned_document::put_with_blob_owner_bounded(
        database,
        transaction,
        PutRequest {
            key: chunk_entity_key(transaction, document_id, record.ordinal)?,
            namespace: CHUNK_LOGICAL_NAMESPACE.to_owned(),
            logical_key: document_chunk_logical_key(document_id, record.ordinal),
            value_json,
            expected_version: None,
            updated_at_ms,
        },
        transaction.owner_user_id(),
        MAX_KNOWLEDGE_CHUNK_DOCUMENT_BYTES,
    )
    .map(|_| ())
}

pub(super) fn read_settings(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
) -> io::Result<Option<SettingsRecord>> {
    let key = owner_key(transaction, KNOWLEDGE_SETTINGS_NAMESPACE, SETTINGS_KEY)?;
    let Some(raw) = database.entity_get(transaction, &key)? else {
        return Ok(None);
    };
    let record: SettingsRecord = serde_json::from_slice(&raw)
        .map_err(|_| invalid_data("knowledge settings record is malformed"))?;
    Ok(Some(record))
}

pub(super) fn write_settings(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    record: &SettingsRecord,
) -> io::Result<()> {
    let raw = serde_json::to_vec(record)
        .map_err(|_| invalid_data("knowledge settings record cannot be encoded"))?;
    database.entity_put(
        transaction,
        owner_key(transaction, KNOWLEDGE_SETTINGS_NAMESPACE, SETTINGS_KEY)?,
        raw,
    )
}
