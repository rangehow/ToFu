use crate::authority::AuthorityDatabase;
use crate::authority::AuthorityTransaction;
use crate::entity::EntityKey;
use crate::generated_tofudb_ir::KNOWLEDGE_ASSET_DOCUMENT_NAMESPACE;
use crate::generated_tofudb_ir::KNOWLEDGE_CHUNK_DOCUMENT_NAMESPACE;
use crate::generated_tofudb_ir::KNOWLEDGE_DOCUMENT_NAMESPACE;
use crate::generated_tofudb_ir::KNOWLEDGE_ENRICHMENT_OWNER_INDEX_NAMESPACE;
use std::io;

pub(super) const DOCUMENT_LOGICAL_NAMESPACE: &str = "knowledge_documents";

pub(super) const CHUNK_LOGICAL_NAMESPACE: &str = "knowledge_chunks";

pub(super) const ASSET_LOGICAL_NAMESPACE: &str = "knowledge_assets";

pub(super) const SETTINGS_KEY: &[u8] = b"settings";

pub(super) const DOCUMENT_SEQUENCE_KEY: &[u8] = b"document_sequence";

pub(super) const ENRICHMENT_STATUSES: [&str; 6] = [
    "not_requested",
    "pending",
    "running",
    "ready",
    "no_vision",
    "failed",
];

pub(super) const DOCUMENT_SCOPES: [&str; 4] = ["draft", "library", "attachment", "shared"];

pub(super) const DOCUMENT_CATEGORIES: [&str; 10] = [
    "all",
    "pdf",
    "document",
    "spreadsheet",
    "presentation",
    "image",
    "email",
    "ebook",
    "text",
    "other",
];

pub(super) const DOCUMENT_SORTS: [&str; 4] =
    ["updated_desc", "created_desc", "name_asc", "size_desc"];

pub(super) const MUTABLE_ASSET_FIELDS: [&str; 6] = [
    "caption",
    "ocr_text",
    "description",
    "enrichment_status",
    "enrichment_model",
    "enrichment_error",
];

pub(super) fn invalid_input(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

pub(super) fn invalid_data(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

pub(super) fn conflict(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::AlreadyExists, message)
}

pub(super) fn is_scoped(scope: &str) -> bool {
    matches!(scope, "library" | "shared")
}

pub(super) fn in_queue_class(status: &str) -> bool {
    matches!(status, "pending" | "running")
}

pub(super) fn in_issue_class(status: &str) -> bool {
    matches!(status, "no_vision" | "failed")
}

fn kind_rank(kind: &str) -> u8 {
    match kind {
        "image" => 0,
        "figure" => 1,
        "table" => 2,
        _ => 3,
    }
}

pub(super) fn category_of(kind: &str) -> &'static str {
    match kind.to_ascii_lowercase().as_str() {
        ".pdf" => "pdf",
        ".doc" | ".docx" | ".odt" | ".rtf" => "document",
        ".xls" | ".xlsx" | ".ods" | ".csv" | ".tsv" => "spreadsheet",
        ".ppt" | ".pptx" | ".odp" => "presentation",
        ".png" | ".jpg" | ".jpeg" | ".gif" | ".webp" | ".bmp" => "image",
        ".eml" => "email",
        ".epub" => "ebook",
        ".txt" | ".md" | ".markdown" | ".json" | ".jsonl" | ".xml" | ".html" | ".htm" | ".yaml"
        | ".yml" | ".toml" | ".ini" | ".cfg" | ".rst" | ".log" | ".tex" | ".bib" | ".srt"
        | ".vtt" | ".sql" | ".py" | ".js" | ".ts" | ".java" | ".c" | ".cpp" | ".h" | ".hpp"
        | ".go" | ".rs" | ".rb" | ".php" | ".sh" | ".bash" | ".zsh" | ".css" | ".scss"
        | ".less" | ".r" | ".m" | ".swift" => "text",
        _ => "other",
    }
}

pub(super) fn is_python_whitespace(character: char) -> bool {
    character.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&character)
}

pub(crate) fn python_strip(value: &str) -> &str {
    value.trim_matches(is_python_whitespace)
}

pub(super) fn python_casefold(value: &str) -> String {
    crate::artifact::python_casefold(value)
}

pub(super) fn seconds(now_unix_ms: u64) -> f64 {
    now_unix_ms as f64 / 1000.0
}

// ---------------------------------------------------------------------------
// Physical key encodings. Length-prefixed text keeps composite keys
// prefix-safe and preserves UTF-8 byte order, which equals SQLite text order.
// ---------------------------------------------------------------------------

pub(super) fn push_text(output: &mut Vec<u8>, value: &str) -> io::Result<()> {
    let length = u16::try_from(value.len())
        .map_err(|_| invalid_input("knowledge identity exceeds its encoded bound"))?;
    output.extend_from_slice(&length.to_be_bytes());
    output.extend_from_slice(value.as_bytes());
    Ok(())
}

pub(super) fn read_text(input: &[u8]) -> io::Result<(String, usize)> {
    if input.len() < 2 {
        return Err(invalid_data("knowledge index value is truncated"));
    }
    let length = u16::from_be_bytes([input[0], input[1]]) as usize;
    if input.len() < 2 + length {
        return Err(invalid_data("knowledge index value is truncated"));
    }
    let text = String::from_utf8(input[2..2 + length].to_vec())
        .map_err(|_| invalid_data("knowledge index value is not UTF-8"))?;
    Ok((text, 2 + length))
}

pub(super) fn owner_key(
    transaction: &AuthorityTransaction,
    namespace: &str,
    raw: &[u8],
) -> io::Result<EntityKey> {
    EntityKey::new(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        namespace,
        raw,
    )
}

pub(super) fn document_raw(document_id: &str) -> io::Result<Vec<u8>> {
    let mut raw = Vec::with_capacity(document_id.len() + 2);
    push_text(&mut raw, document_id)?;
    Ok(raw)
}

pub(super) fn parse_chunk_key(raw: &[u8]) -> io::Result<(String, u64)> {
    let (document_id, consumed) = read_text(raw)?;
    let ordinal = raw
        .get(consumed..)
        .filter(|tail| tail.len() == 4)
        .map(|tail| u32::from_be_bytes(tail.try_into().expect("4-byte tail")))
        .ok_or_else(|| invalid_data("knowledge chunk key is truncated"))?;
    Ok((document_id, u64::from(ordinal)))
}

fn chunk_raw(document_id: &str, ordinal: u64) -> io::Result<Vec<u8>> {
    let ordinal = u32::try_from(ordinal)
        .map_err(|_| invalid_input("knowledge chunk ordinal exceeds its encoded bound"))?;
    let mut raw = document_raw(document_id)?;
    raw.extend_from_slice(&ordinal.to_be_bytes());
    Ok(raw)
}

pub(super) fn asset_raw(asset_id: &str) -> io::Result<Vec<u8>> {
    let mut raw = Vec::with_capacity(asset_id.len() + 2);
    push_text(&mut raw, asset_id)?;
    Ok(raw)
}

pub(super) fn ordinal_raw(document_id: &str, ordinal: u64) -> io::Result<Vec<u8>> {
    chunk_raw(document_id, ordinal)
}

pub(super) fn link_raw(
    document_id: &str,
    chunk_ordinal: u64,
    reference_ordinal: u64,
    asset_id: &str,
) -> io::Result<Vec<u8>> {
    let chunk_ordinal = u32::try_from(chunk_ordinal)
        .map_err(|_| invalid_input("knowledge chunk ordinal exceeds its encoded bound"))?;
    let reference_ordinal = u32::try_from(reference_ordinal).map_err(|_| {
        invalid_input("knowledge asset reference ordinal exceeds its encoded bound")
    })?;
    let mut raw = document_raw(document_id)?;
    raw.extend_from_slice(&chunk_ordinal.to_be_bytes());
    raw.extend_from_slice(&reference_ordinal.to_be_bytes());
    push_text(&mut raw, asset_id)?;
    Ok(raw)
}

pub(super) fn reverse_raw(
    asset_id: &str,
    document_id: &str,
    chunk_ordinal: u64,
) -> io::Result<Vec<u8>> {
    let chunk_ordinal = u32::try_from(chunk_ordinal)
        .map_err(|_| invalid_input("knowledge chunk ordinal exceeds its encoded bound"))?;
    let mut raw = asset_raw(asset_id)?;
    push_text(&mut raw, document_id)?;
    raw.extend_from_slice(&chunk_ordinal.to_be_bytes());
    Ok(raw)
}

pub(super) fn term_raw(term: &str, document_id: &str, chunk_ordinal: u64) -> io::Result<Vec<u8>> {
    let chunk_ordinal = u32::try_from(chunk_ordinal)
        .map_err(|_| invalid_input("knowledge chunk ordinal exceeds its encoded bound"))?;
    let mut raw = Vec::with_capacity(term.len() + document_id.len() + 8);
    push_text(&mut raw, term)?;
    push_text(&mut raw, document_id)?;
    raw.extend_from_slice(&chunk_ordinal.to_be_bytes());
    Ok(raw)
}

pub(super) fn queue_raw(
    kind: &str,
    created_at: f64,
    document_id: &str,
    ordinal: u64,
) -> io::Result<Vec<u8>> {
    let ordinal = u32::try_from(ordinal)
        .map_err(|_| invalid_input("knowledge asset ordinal exceeds its encoded bound"))?;
    // created_at is validated finite and non-negative with -0.0 normalized, so
    // IEEE-754 bit order equals numeric order for every reachable value.
    let mut raw = Vec::with_capacity(document_id.len() + 16);
    raw.push(kind_rank(kind));
    raw.extend_from_slice(&created_at.to_bits().to_be_bytes());
    push_text(&mut raw, document_id)?;
    raw.extend_from_slice(&ordinal.to_be_bytes());
    Ok(raw)
}

pub(super) fn document_chunk_logical_key(document_id: &str, ordinal: u64) -> String {
    format!("{}:{document_id}:{ordinal}", document_id.len())
}

pub(super) fn document_entity_key(
    transaction: &AuthorityTransaction,
    document_id: &str,
) -> io::Result<EntityKey> {
    owner_key(
        transaction,
        KNOWLEDGE_DOCUMENT_NAMESPACE,
        &document_raw(document_id)?,
    )
}

pub(super) fn chunk_entity_key(
    transaction: &AuthorityTransaction,
    document_id: &str,
    ordinal: u64,
) -> io::Result<EntityKey> {
    owner_key(
        transaction,
        KNOWLEDGE_CHUNK_DOCUMENT_NAMESPACE,
        &chunk_raw(document_id, ordinal)?,
    )
}

pub(super) fn asset_entity_key(
    transaction: &AuthorityTransaction,
    asset_id: &str,
) -> io::Result<EntityKey> {
    owner_key(
        transaction,
        KNOWLEDGE_ASSET_DOCUMENT_NAMESPACE,
        &asset_raw(asset_id)?,
    )
}

pub(super) fn owner_index_entity_key(transaction: &AuthorityTransaction) -> io::Result<EntityKey> {
    EntityKey::new(
        transaction.tenant_id(),
        crate::conversation_header::TENANT_GLOBAL_OWNER_ID,
        KNOWLEDGE_ENRICHMENT_OWNER_INDEX_NAMESPACE,
        &transaction.owner_user_id().to_be_bytes(),
    )
}

// ---------------------------------------------------------------------------
// Bounded scans. Completeness is fail-closed: a scan that reaches its bound
// with more rows pending is a resource-exhausted error, never silent
// truncation.
// ---------------------------------------------------------------------------

pub(super) fn scan_prefix(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    namespace: &str,
    prefix: &[u8],
    maximum: usize,
) -> io::Result<Vec<(EntityKey, Vec<u8>)>> {
    let (mut cursor, end) = EntityKey::prefix_range(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        namespace,
        prefix,
    )?;
    let mut rows = Vec::new();
    loop {
        let page_limit = crate::generated_tofudb_ir::MAX_ENTITY_RANGE_ROWS;
        let page = database.entity_scan(transaction, &cursor, &end, page_limit)?;
        if page.is_empty() {
            return Ok(rows);
        }
        let overflow = rows.len() + page.len() > maximum;
        let mut successor = page.last().expect("non-empty page").0.key_bytes().to_vec();
        successor.push(0);
        let full_page = page.len() == page_limit;
        rows.extend(page);
        if overflow {
            return Err(crate::resource_exhaustion::domain_bound(
                "knowledge scan exceeds its row bound",
            ));
        }
        if !full_page {
            return Ok(rows);
        }
        cursor = owner_key(transaction, namespace, &successor)?;
    }
}
