//! Independent, disposable conversation-search projection.
//!
//! This module owns a separate Tofu-DB authority directory. Each conversation
//! has one stable scope: per-item rows (a Turn at its projection revision, or
//! an immutable archive) are added and retracted individually, so a dirty
//! event costs what changed, never the whole conversation. A new scope stays
//! invisible until its first publish; afterwards every scope write bumps the
//! header revision that query continuations bind to. Small per-chunk n-gram
//! summaries reject most candidates before any text chunk is materialized.
//! The source authority remains the sole owner of durable user state; this
//! store may always be deleted and rebuilt from its dirty set.

use std::io;
use std::path::Path;
use std::sync::Arc;

use blake3::Hasher;

use crate::authority::{AuthorityDatabase, AuthorityTransaction};
use crate::entity::EntityKey;
use crate::generated_conversation_search::{CHUNK_CHARACTERS, SOURCE_PAGE_ROWS};
use crate::vfs::Vfs;

#[path = "turn_search_projection_recovery.rs"]
mod recovery;

#[path = "turn_search_posting_codec.rs"]
mod posting_codec;

#[path = "turn_search_generation_dictionary.rs"]
mod generation_dictionary;

#[path = "turn_search_query.rs"]
mod query;
pub use query::ConversationSearchPage;
pub(crate) use query::{search_page_with_coverage_in_database, ConversationSearchPageWithCoverage};

const HEADER_NAMESPACE: &str = "search_header_v1";
const ACTIVE_NAMESPACE: &str = "search_active_v1";
// The header of a scope that has never been published (first indexing).
const BUILD_NAMESPACE: &str = "search_build_v1";
const TURN_META_NAMESPACE: &str = "search_turn_meta_v1";
const TURN_TEXT_NAMESPACE: &str = "search_turn_text_v1";
// One state row per indexed item of a scope: the source revision it was read
// at and the rows it wrote. Pending and running Turns have none.
const ITEM_NAMESPACE: &str = "search_items_v1";
// The entries of an item record too large for one entity value (a long
// compaction archive names one entry per archived message), in pages that
// each fit the engine's inline value bound; the state row counts them.
const ITEM_ENTRIES_NAMESPACE: &str = "search_item_entries_v1";
const ITEM_TURN: u8 = 0;
const ITEM_ARCHIVE: u8 = 1;
// Item state flag: the entries live in ITEM_ENTRIES_NAMESPACE pages.
const ITEM_FLAG_PAGED: u8 = 4;
const MAX_ITEM_ROW_BYTES: usize = crate::generated_tofudb_ir::MAX_ENTITY_INLINE_VALUE_BYTES;
const ITEM_SCAN_BATCH: usize = crate::generated_tofudb_ir::MAX_ENTITY_RANGE_ROWS;
// Per-owner, beside the format marker: the newest source backfill generation
// observed. Every backfill keeps its rebuild contract: a scope built before
// it is rebuilt from nothing once (`Header::built_generation`).
const REBUILD_KEY: &[u8] = b"rebuild";
const USAGE_NAMESPACE: &str = "search_usage_v1";
const USAGE_KEY: &[u8] = b"logical_bytes";
// Owner-level gram posting index: one packed row per width-1/2/3 gram digest
// with stable IDs for the conversation scopes whose
// title, id, or some chunk emitted it. A query resolves its candidate
// conversations through a handful of prefix scans here instead of opening
// every conversation's meta namespace. The index is a candidate filter only:
// every candidate still runs the exact legacy per-conversation verification.
const GRAM_NAMESPACE: &str = "search_gram_postings_v1";
// Per-owner lifecycle of the posting index, durable beside the format marker
// (that namespace is the one a versioned wipe never retires): absent on
// legacy projections (reader walks), BUILDING after a versioned wipe until
// the first complete backfill (reader walks), READY to serve candidate sets,
// or DEGRADED after an emission tripped the owner budget (reader walks;
// sticky until the next versioned wipe).
const GRAM_STATE_KEY: &[u8] = b"gram_index";
const GRAM_STATE_BUILDING: u8 = 0;
const GRAM_STATE_READY: u8 = 1;
const GRAM_STATE_DEGRADED: u8 = 2;
const GRAM_RETIRE_SCAN_BATCH: usize = 64;
// Conversation scopes whose gram emission overflowed a write bound are
// listed here so the reader treats them as unconditional candidates (the
// exact legacy walk verifies them); the rest of the owner keeps the index.
const GRAM_EXCLUSION_NAMESPACE: &str = "search_gram_excluded_v1";
// One full entity-scan page; an owner with this many excluded scopes
// takes the unfiltered walk (the index is not earning its keep there).
const GRAM_EXCLUSION_SCAN_CAP: usize = crate::generated_tofudb_ir::MAX_ENTITY_RANGE_ROWS;
// Posting lists preserve the existing 255-scope selectivity boundary,
// encoding stable owner-scoped IDs as canonical delta varints; a gram in more conversations promotes to a universal marker the
// reader treats as unfilterable for that gram.
const GRAM_LIST_MAX_ENTRIES: usize = 255;
// Emission/removal bounds keep every projection transaction far below the
// engine's 14,336-distinct-write and 6,144-point-witness ceilings: an append
// emits at most this many posting updates before excluding the conversation
// (one read-modify-write each, plus the page's ordinary reads), and a
// retraction removes at most this many (leftovers stay charged and linger as
// false candidates until the next versioned wipe).
const GRAM_APPEND_OP_CAP: usize = 5_500;
const GRAM_REMOVE_OP_CAP: usize = 6_000;
const FORMAT_VERSION: u8 = crate::generated_conversation_search::PROJECTION_FORMAT_VERSION;
// Oldest owner-marker format this reader recognizes. Every format from it
// through FORMAT_VERSION rebuilds the disposable projection; a newer marker
// belongs to a newer binary and fails closed (downgrades need export/restore).
const FIRST_MARKER_FORMAT_VERSION: u8 = 2;
const BLOOM_BYTES: usize = 2_048;
const BLOOM_HASHES: usize = 3;
const TEXT_CHUNK_BYTES: usize = 6_000;
const MAX_SEARCH_TEXT_BYTES: usize = CHUNK_CHARACTERS * 4;
const MAX_ID_BYTES: usize = 512;
const MAX_GENERATION_BYTES: usize = 128;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TurnSearchDocument {
    pub turn_id: String,
    pub ordinal: u64,
    pub search_text: String,
    pub chunk_index: u32,
    pub role: String,
    pub match_field: String,
}

/// Chunk identity prefix of retained archive (and frozen pre-Turn) messages;
/// such text has no live Turn to address.
pub(crate) const ARCHIVED_SOURCE_PREFIX: &str = "history:";

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
pub struct ConversationSearchHit {
    pub id: String,
    pub snippet: String,
    pub role: Option<String>,
    pub match_field: String,
    /// The matching chunk's live main-lane Turn and its lane ordinal; both
    /// null for title/id hits and for retained archive text.
    pub turn_id: Option<String>,
    pub ordinal: Option<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConversationSearchRequest {
    pub tenant_id: u64,
    pub owner_user_id: u64,
    pub query: String,
    pub limit: usize,
    pub snippet_radius: usize,
}

pub(crate) struct OpenTurnSearchProjection {
    pub(crate) database: AuthorityDatabase,
    maximum_logical_bytes_per_owner: u64,
    // Runtime-only: persisted coverage is not proof that this launch has
    // validated the source UUID or checked the authority's pending work.
    admission_source: Option<uuid::Uuid>,
    admitted_owners: std::collections::BTreeSet<(u64, u64)>,
    // Runtime-only copy of each owner's durable `REBUILD_KEY` row once this
    // launch has read or written it, so an unchanged generation costs no read.
    observed_rebuild_generations: std::collections::BTreeMap<(u64, u64), u64>,
    stop: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
}

/// A conversation scope's header, stored as the ordered HEADER row and the
/// ACTIVE row once published, and as the BUILD row before.
#[derive(Clone)]
struct Header {
    conversation_id: String,
    /// Stable for the life of the conversation's index: keys every item row,
    /// the posting dictionary entry and the exclusion marker.
    scope: String,
    /// Bumped by every scope write; query continuations bind to it.
    revision: u64,
    updated_at_ms: u64,
    title: String,
    /// Logical bytes of the scope's item rows (meta, text and state rows).
    item_bytes: u64,
    /// Items reported as partial coverage (larger than one source page).
    incomplete_items: u64,
    chunk_count: u64,
    /// The source backfill generation this scope was last built from nothing
    /// at; an older one than the newest observed makes the next diff a
    /// complete rebuild.
    built_generation: u64,
    bloom: [u8; BLOOM_BYTES],
}

/// The newest source backfill generation observed for this owner.
fn read_rebuild_generation(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
) -> io::Result<u64> {
    let stored_key = key(transaction, "search_format", REBUILD_KEY)?;
    match database.entity_get(transaction, &stored_key)? {
        None => Ok(0),
        Some(raw) => {
            let bytes: [u8; 8] = raw
                .try_into()
                .map_err(|_| invalid_data("search rebuild generation is malformed"))?;
            Ok(u64::from_be_bytes(bytes))
        }
    }
}

impl Header {
    /// The continuation binding: a pending conversation restarts whenever
    /// its scope was written after the cursor was issued.
    fn generation(&self) -> String {
        format!("{}.{}", self.scope, self.revision)
    }

    fn has_chunks(&self) -> bool {
        self.chunk_count != 0
    }

    fn source_incomplete(&self) -> bool {
        self.incomplete_items != 0
    }
}

struct TurnMeta {
    conversation_id: String,
    scope: String,
    turn_id: String,
    ordinal: u64,
    chunk_count: u16,
    bloom: [u8; BLOOM_BYTES],
    chunk_index: u32,
    role: String,
    match_field: String,
}

fn invalid_input(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn invalid_data(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn validate_identity(value: &str, name: &str, maximum: usize) -> io::Result<()> {
    if value.is_empty() || value.len() > maximum || value.as_bytes().contains(&0) {
        return Err(invalid_input(name));
    }
    Ok(())
}

fn digest(domain: &[u8], parts: &[&[u8]]) -> [u8; 32] {
    let mut hasher = Hasher::new();
    hasher.update(domain);
    for part in parts {
        hasher.update(&(*part).len().to_be_bytes());
        hasher.update(part);
    }
    *hasher.finalize().as_bytes()
}

fn conversation_digest(conversation_id: &str) -> [u8; 32] {
    digest(
        b"tofu-db:turn-search:conversation:v1\0",
        &[conversation_id.as_bytes()],
    )
}

fn scope_digest(conversation_id: &str, scope: &str) -> [u8; 32] {
    digest(
        b"tofu-db:turn-search:scope:v1\0",
        &[conversation_id.as_bytes(), scope.as_bytes()],
    )
}

fn item_digest(id: &str) -> [u8; 32] {
    digest(b"tofu-db:turn-search:item:v1\0", &[id.as_bytes()])
}

fn turn_digest(turn_id: &str) -> [u8; 32] {
    digest(b"tofu-db:turn-search:turn:v1\0", &[turn_id.as_bytes()])
}

const BLOOM_GRAM_DOMAIN: &[u8] = b"tofu-db:turn-search:gram:v1\0";
const POSTING_GRAM_DOMAIN: &[u8] = b"tofu-db:turn-search:gram-posting:v1\0";

#[inline]
fn short_domain_digest(domain: &[u8], gram: &[u8]) -> [u8; 32] {
    // 1..3 Unicode scalars are at most 12 UTF-8 bytes; domain (<=36) + 8-byte
    // length + 12-byte gram <= 56 bytes, fitting a single 64-byte BLAKE3 block
    // without initializing a 1,912-byte `blake3::Hasher`.
    let total = domain.len() + 8 + gram.len();
    if total <= 64 {
        let mut buf = [0u8; 64];
        buf[..domain.len()].copy_from_slice(domain);
        buf[domain.len()..domain.len() + 8].copy_from_slice(&gram.len().to_be_bytes());
        buf[domain.len() + 8..total].copy_from_slice(gram);
        *blake3::hash(&buf[..total]).as_bytes()
    } else {
        digest(domain, &[gram])
    }
}

fn bloom_gram_digest(gram: &[u8]) -> [u8; 32] {
    short_domain_digest(BLOOM_GRAM_DOMAIN, gram)
}

fn gram_digest(gram: &[u8]) -> [u8; 32] {
    short_domain_digest(POSTING_GRAM_DOMAIN, gram)
}

enum GramList {
    Omni,
    Entries(Vec<u64>),
}

fn decode_gram_list(input: &[u8]) -> io::Result<GramList> {
    if input.first().copied() != Some(FORMAT_VERSION) {
        return Err(invalid_data(
            "search gram posting list version is unsupported",
        ));
    }
    match input.get(1) {
        Some(1) if input.len() == 2 => Ok(GramList::Omni),
        Some(0) => Ok(GramList::Entries(posting_codec::decode(
            &input[2..],
            crate::generated_tofudb_ir::MAX_ENTITY_INLINE_VALUE_BYTES - 2,
            GRAM_LIST_MAX_ENTRIES,
        )?)),
        _ => Err(invalid_data("search gram posting list is malformed")),
    }
}

fn encode_gram_entries(entries: &[u64]) -> io::Result<Vec<u8>> {
    if entries.len() > GRAM_LIST_MAX_ENTRIES {
        return Err(invalid_data("search gram posting list exceeds entry bound"));
    }
    let encoded = posting_codec::encode(
        entries,
        crate::generated_tofudb_ir::MAX_ENTITY_INLINE_VALUE_BYTES - 2,
    )?;
    let mut output = Vec::with_capacity(2 + encoded.len());
    output.extend_from_slice(&[FORMAT_VERSION, 0]);
    output.extend_from_slice(&encoded);
    Ok(output)
}

fn gram_state_key(transaction: &AuthorityTransaction) -> io::Result<EntityKey> {
    key(transaction, "search_format", GRAM_STATE_KEY)
}

fn read_gram_state(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
) -> io::Result<Option<u8>> {
    let stored_key = gram_state_key(transaction)?;
    match database.entity_get(transaction, &stored_key)? {
        None => Ok(None),
        Some(raw) if raw.len() == 1 && raw[0] <= GRAM_STATE_DEGRADED => Ok(Some(raw[0])),
        Some(_) => Err(invalid_data("search gram index state is malformed")),
    }
}

// Posting values are candidate hints, encoded by posting_codec using stable
// generation_dictionary IDs of scopes. Exact verification re-reads title, id
// and text.

fn key(transaction: &AuthorityTransaction, namespace: &str, raw: &[u8]) -> io::Result<EntityKey> {
    EntityKey::new(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        namespace,
        raw,
    )
}

fn build_key(transaction: &AuthorityTransaction, conversation_id: &str) -> io::Result<EntityKey> {
    key(
        transaction,
        BUILD_NAMESPACE,
        &conversation_digest(conversation_id),
    )
}

fn active_key(transaction: &AuthorityTransaction, conversation_id: &str) -> io::Result<EntityKey> {
    key(
        transaction,
        ACTIVE_NAMESPACE,
        &conversation_digest(conversation_id),
    )
}

fn scope_prefix(conversation_id: &str, scope: &str) -> Vec<u8> {
    scope_digest(conversation_id, scope).to_vec()
}

fn scope_range(
    transaction: &AuthorityTransaction,
    namespace: &str,
    conversation_id: &str,
    scope: &str,
) -> io::Result<(EntityKey, EntityKey)> {
    EntityKey::prefix_range(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        namespace,
        &scope_prefix(conversation_id, scope),
    )
}

fn header_key_matches(raw_key: &[u8], updated_at_ms: u64, conversation_id: &str) -> bool {
    let id = conversation_id.as_bytes();
    raw_key.len() == 8 + id.len() + 1
        && raw_key[..8] == (u64::MAX - updated_at_ms).to_be_bytes()
        && raw_key[8..8 + id.len()]
            .iter()
            .zip(id)
            .all(|(actual, expected)| *actual == !*expected)
        && raw_key[8 + id.len()] == u8::MAX
}

fn header_key(
    transaction: &AuthorityTransaction,
    updated_at_ms: u64,
    conversation_id: &str,
) -> io::Result<EntityKey> {
    let mut raw = Vec::with_capacity(8 + conversation_id.len() + 1);
    raw.extend_from_slice(&(u64::MAX - updated_at_ms).to_be_bytes());
    raw.extend(conversation_id.as_bytes().iter().map(|byte| !byte));
    raw.push(u8::MAX);
    key(transaction, HEADER_NAMESPACE, &raw)
}

// Every chunk document of one (ordinal, turn) pair shares this META prefix;
// a Turn ID never contains NUL, so the prefix names exactly that pair.
fn turn_meta_prefix(conversation_id: &str, scope: &str, ordinal: u64, turn_id: &str) -> Vec<u8> {
    let mut raw = scope_prefix(conversation_id, scope);
    raw.extend_from_slice(&ordinal.to_be_bytes());
    raw.extend_from_slice(turn_id.as_bytes());
    raw.push(0);
    raw
}

fn turn_meta_key(
    transaction: &AuthorityTransaction,
    conversation_id: &str,
    scope: &str,
    ordinal: u64,
    turn_id: &str,
    chunk_index: u32,
) -> io::Result<EntityKey> {
    let mut raw = turn_meta_prefix(conversation_id, scope, ordinal, turn_id);
    raw.extend_from_slice(&chunk_index.to_be_bytes());
    key(transaction, TURN_META_NAMESPACE, &raw)
}

fn turn_text_prefix(conversation_id: &str, scope: &str, ordinal: u64, turn_id: &str) -> Vec<u8> {
    let mut raw = scope_prefix(conversation_id, scope);
    raw.extend_from_slice(&ordinal.to_be_bytes());
    raw.extend_from_slice(&turn_digest(turn_id));
    raw
}

fn turn_text_key(
    transaction: &AuthorityTransaction,
    conversation_id: &str,
    scope: &str,
    ordinal: u64,
    turn_id: &str,
    chunk_index: u32,
    chunk: u16,
) -> io::Result<EntityKey> {
    let mut raw = turn_text_prefix(conversation_id, scope, ordinal, turn_id);
    raw.extend_from_slice(&chunk_index.to_be_bytes());
    raw.extend_from_slice(&chunk.to_be_bytes());
    key(transaction, TURN_TEXT_NAMESPACE, &raw)
}

fn item_key(
    transaction: &AuthorityTransaction,
    conversation_id: &str,
    scope: &str,
    item: &ScopeItemKey,
) -> io::Result<EntityKey> {
    let mut raw = scope_prefix(conversation_id, scope);
    raw.push(item.kind);
    raw.extend_from_slice(&item_digest(&item.id));
    key(transaction, ITEM_NAMESPACE, &raw)
}

fn item_entries_key(
    transaction: &AuthorityTransaction,
    conversation_id: &str,
    scope: &str,
    item: &ScopeItemKey,
    page: u32,
) -> io::Result<EntityKey> {
    let mut raw = scope_prefix(conversation_id, scope);
    raw.push(item.kind);
    raw.extend_from_slice(&item_digest(&item.id));
    raw.extend_from_slice(&page.to_be_bytes());
    key(transaction, ITEM_ENTRIES_NAMESPACE, &raw)
}

fn push_string(output: &mut Vec<u8>, value: &str) -> io::Result<()> {
    let length =
        u16::try_from(value.len()).map_err(|_| invalid_input("search identity too long"))?;
    output.extend_from_slice(&length.to_be_bytes());
    output.extend_from_slice(value.as_bytes());
    Ok(())
}

fn read_str<'a>(input: &mut &'a [u8]) -> io::Result<&'a str> {
    if input.len() < 2 {
        return Err(invalid_data("search projection string is truncated"));
    }
    let length = u16::from_be_bytes(
        input[..2]
            .try_into()
            .map_err(|_| invalid_data("search projection string is truncated"))?,
    ) as usize;
    *input = &input[2..];
    if input.len() < length {
        return Err(invalid_data("search projection string is truncated"));
    }
    let value = std::str::from_utf8(&input[..length])
        .map_err(|_| invalid_data("search projection string is not UTF-8"))?;
    *input = &input[length..];
    Ok(value)
}

fn read_string(input: &mut &[u8]) -> io::Result<String> {
    read_str(input).map(str::to_owned)
}

fn take_u64(input: &mut &[u8]) -> io::Result<u64> {
    if input.len() < 8 {
        return Err(invalid_data("search projection integer is truncated"));
    }
    let value = u64::from_be_bytes(
        input[..8]
            .try_into()
            .map_err(|_| invalid_data("search projection integer is truncated"))?,
    );
    *input = &input[8..];
    Ok(value)
}

fn take_u16(input: &mut &[u8]) -> io::Result<u16> {
    if input.len() < 2 {
        return Err(invalid_data("search projection integer is truncated"));
    }
    let value = u16::from_be_bytes(
        input[..2]
            .try_into()
            .map_err(|_| invalid_data("search projection integer is truncated"))?,
    );
    *input = &input[2..];
    Ok(value)
}

fn finish_decode(input: &[u8]) -> io::Result<()> {
    if input.is_empty() {
        Ok(())
    } else {
        Err(invalid_data("search projection record has trailing bytes"))
    }
}

fn encode_header(header: &Header) -> io::Result<Vec<u8>> {
    let mut output = vec![FORMAT_VERSION];
    for value in [
        header.updated_at_ms,
        header.revision,
        header.item_bytes,
        header.incomplete_items,
        header.chunk_count,
        header.built_generation,
    ] {
        output.extend_from_slice(&value.to_be_bytes());
    }
    push_string(&mut output, &header.conversation_id)?;
    push_string(&mut output, &header.scope)?;
    push_string(&mut output, &header.title)?;
    output.extend_from_slice(&header.bloom);
    Ok(output)
}

/// Owner bytes reserved for one scope header: its ordered, active and build
/// copies plus their keys. Item rows are charged separately (`item_bytes`).
fn header_charge(header: &Header) -> io::Result<u64> {
    reserved_header_bytes(encode_header(header)?.len(), header.conversation_id.len())
}

fn reserved_header_bytes(encoded_bytes: usize, id_bytes: usize) -> io::Result<u64> {
    encoded_bytes
        .checked_mul(3)
        .and_then(|n| id_bytes.checked_mul(2).and_then(|ids| n.checked_add(ids)))
        .and_then(|n| n.checked_add(128))
        .map(|n| n as u64)
        .ok_or_else(|| {
            crate::resource_exhaustion::accounting_overflow("search header reservation overflow")
        })
}

#[allow(clippy::large_enum_variant)]
enum HeaderBloomPrecheck<'a> {
    Rejected {
        updated_at_ms: u64,
        chunk_count: u64,
        conversation_id: &'a str,
    },
    Matched(Header),
}

/// Single-pass header validation with optional zero-allocation bloom pre-check.
/// Performs identical framing, UTF-8, scope-length, trailing-byte, and key
/// validation as `decode_header` + `header_key_matches`, skipping all three
/// `String` allocations when `bloom_bits` rejects the header.
fn decode_header_with_bloom_precheck<'a>(
    stored_key: &[u8],
    mut input: &'a [u8],
    bloom_bits: Option<&[usize]>,
) -> io::Result<HeaderBloomPrecheck<'a>> {
    if input.first().copied() != Some(FORMAT_VERSION) {
        return Err(invalid_data("search header version is unsupported"));
    }
    input = &input[1..];
    let updated_at_ms = take_u64(&mut input)?;
    let revision = take_u64(&mut input)?;
    let item_bytes = take_u64(&mut input)?;
    let incomplete_items = take_u64(&mut input)?;
    let chunk_count = take_u64(&mut input)?;
    let built_generation = take_u64(&mut input)?;
    let conversation_id = read_str(&mut input)?;
    let scope = read_str(&mut input)?;
    let title = read_str(&mut input)?;
    if input.len() < BLOOM_BYTES {
        return Err(invalid_data("search conversation bloom is truncated"));
    }
    let bloom_slice: &[u8; BLOOM_BYTES] = input[..BLOOM_BYTES]
        .try_into()
        .map_err(|_| invalid_data("search conversation bloom is truncated"))?;
    finish_decode(&input[BLOOM_BYTES..])?;
    if scope.is_empty() || scope.len() > MAX_GENERATION_BYTES {
        return Err(invalid_data("search header scope is malformed"));
    }
    if !header_key_matches(stored_key, updated_at_ms, conversation_id) {
        return Err(invalid_data("search header order key is malformed"));
    }
    if let Some(bits) = bloom_bits {
        if !bloom_might_contain(bloom_slice, bits) {
            return Ok(HeaderBloomPrecheck::Rejected {
                updated_at_ms,
                chunk_count,
                conversation_id,
            });
        }
    }
    Ok(HeaderBloomPrecheck::Matched(Header {
        conversation_id: conversation_id.to_owned(),
        scope: scope.to_owned(),
        revision,
        updated_at_ms,
        title: title.to_owned(),
        item_bytes,
        incomplete_items,
        chunk_count,
        built_generation,
        bloom: *bloom_slice,
    }))
}

fn decode_header(mut input: &[u8]) -> io::Result<Header> {
    if input.first().copied() != Some(FORMAT_VERSION) {
        return Err(invalid_data("search header version is unsupported"));
    }
    input = &input[1..];
    let updated_at_ms = take_u64(&mut input)?;
    let revision = take_u64(&mut input)?;
    let item_bytes = take_u64(&mut input)?;
    let incomplete_items = take_u64(&mut input)?;
    let chunk_count = take_u64(&mut input)?;
    let built_generation = take_u64(&mut input)?;
    let conversation_id = read_string(&mut input)?;
    let scope = read_string(&mut input)?;
    let title = read_string(&mut input)?;
    if input.len() < BLOOM_BYTES {
        return Err(invalid_data("search conversation bloom is truncated"));
    }
    let mut bloom = [0; BLOOM_BYTES];
    bloom.copy_from_slice(&input[..BLOOM_BYTES]);
    finish_decode(&input[BLOOM_BYTES..])?;
    if scope.is_empty() || scope.len() > MAX_GENERATION_BYTES {
        return Err(invalid_data("search header scope is malformed"));
    }
    Ok(Header {
        conversation_id,
        scope,
        revision,
        updated_at_ms,
        title,
        item_bytes,
        incomplete_items,
        chunk_count,
        built_generation,
        bloom,
    })
}

/// The (identity, kind) of one source item a scope indexes: a Turn by its
/// Turn ID, or a compaction archive by its archive ID.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct ScopeItemKey {
    pub kind: u8,
    pub id: String,
}

impl ScopeItemKey {
    pub(crate) fn turn(id: &str) -> Self {
        Self {
            kind: ITEM_TURN,
            id: id.to_owned(),
        }
    }

    pub(crate) fn archive(id: &str) -> Self {
        Self {
            kind: ITEM_ARCHIVE,
            id: id.to_owned(),
        }
    }
}

/// The difference between a scope and its source (`diff_scope`).
#[derive(Debug, Default, Eq, PartialEq)]
pub(crate) struct ScopeDiff {
    /// Recorded items to retract before anything is indexed again.
    pub retract: Vec<ScopeItemKey>,
    /// Turns to read at the revision their updated-index row names.
    pub turns: Vec<(String, u64)>,
    /// Archives to read.
    pub archives: Vec<String>,
    /// The scope predates the newest explicit backfill: `retract` holds every
    /// recorded item and the retraction marks the scope rebuilt.
    pub rebuild: bool,
}

/// One source item's contribution to a scope write.
pub(crate) enum ScopeItemContent<'a> {
    /// Settled but never searchable (outside the main lane).
    Hidden,
    /// Reported as partial coverage; nothing was read.
    Oversized,
    /// A run of the item's documents; `last` when no later run follows.
    Documents {
        documents: &'a [TurnSearchDocument],
        last: bool,
    },
}

pub(crate) struct ScopeItem<'a> {
    pub key: &'a ScopeItemKey,
    pub revision: u64,
    pub content: ScopeItemContent<'a>,
}

/// The chunk documents one item wrote under one (ordinal, turn) identity.
#[derive(Clone, Debug, Eq, PartialEq)]
struct ItemEntry {
    ordinal: u64,
    turn_id: String,
    documents: u32,
}

/// What a scope recorded for one item: the source revision it was read at
/// (Turns; archives are immutable and record zero), whether it was reported
/// as partial coverage, the rows it wrote, the bytes charged for them, and
/// whether its last document is written. An item whose documents span
/// several transactions is recorded after each one; an incomplete record
/// (an interrupted write) is retracted and read again.
#[derive(Clone, Debug, Eq, PartialEq)]
struct ItemState {
    item: ScopeItemKey,
    revision: u64,
    oversized: bool,
    complete: bool,
    charged_bytes: u64,
    entries: Vec<ItemEntry>,
}

impl ItemState {
    fn documents(&self) -> u64 {
        self.entries
            .iter()
            .map(|entry| u64::from(entry.documents))
            .sum()
    }
}

/// The stored rows of one item record: its state row and, when the entries
/// do not fit beside it in one entity value, their pages.
#[derive(Debug, Eq, PartialEq)]
struct ItemRows {
    state: Vec<u8>,
    pages: Vec<Vec<u8>>,
}

fn encode_item_entry(output: &mut Vec<u8>, entry: &ItemEntry) -> io::Result<()> {
    output.extend_from_slice(&entry.ordinal.to_be_bytes());
    push_string(output, &entry.turn_id)?;
    output.extend_from_slice(&entry.documents.to_be_bytes());
    Ok(())
}

/// A record whose entries fit its state row keeps them inline (the format
/// every record had before paging). A larger one moves them into pages packed
/// in order up to the entity value bound; one entry always fits a page
/// (MAX_ID_BYTES). Entries only ever grow, so a record never returns inline,
/// earlier pages keep their bytes and the rows' total size never shrinks.
fn encode_item(state: &ItemState) -> io::Result<ItemRows> {
    let flags = u8::from(state.oversized) | u8::from(state.complete) << 1;
    let mut head = vec![FORMAT_VERSION, state.item.kind, flags];
    head.extend_from_slice(&state.revision.to_be_bytes());
    head.extend_from_slice(&state.charged_bytes.to_be_bytes());
    push_string(&mut head, &state.item.id)?;
    let entries = u32::try_from(state.entries.len())
        .map_err(|_| invalid_input("search item has too many entries"))?;
    head.extend_from_slice(&entries.to_be_bytes());
    let mut inline = head.clone();
    for entry in &state.entries {
        encode_item_entry(&mut inline, entry)?;
    }
    if inline.len() <= MAX_ITEM_ROW_BYTES {
        return Ok(ItemRows {
            state: inline,
            pages: Vec::new(),
        });
    }
    let mut pages = Vec::new();
    let mut page = vec![FORMAT_VERSION];
    let mut encoded = Vec::new();
    for entry in &state.entries {
        encoded.clear();
        encode_item_entry(&mut encoded, entry)?;
        if page.len() + encoded.len() > MAX_ITEM_ROW_BYTES {
            pages.push(std::mem::replace(&mut page, vec![FORMAT_VERSION]));
        }
        page.extend_from_slice(&encoded);
    }
    pages.push(page);
    head[2] |= ITEM_FLAG_PAGED;
    let page_count =
        u32::try_from(pages.len()).map_err(|_| invalid_input("search item has too many pages"))?;
    head.extend_from_slice(&page_count.to_be_bytes());
    Ok(ItemRows { state: head, pages })
}

/// Logical bytes of an item record's rows (keys and values), as charged.
fn item_rows_bytes(
    transaction: &AuthorityTransaction,
    conversation_id: &str,
    scope: &str,
    item: &ScopeItemKey,
    rows: &ItemRows,
) -> io::Result<u64> {
    let mut bytes = item_key(transaction, conversation_id, scope, item)?
        .key_bytes()
        .len()
        + rows.state.len();
    if !rows.pages.is_empty() {
        let page_key = item_entries_key(transaction, conversation_id, scope, item, 0)?;
        for page in &rows.pages {
            bytes += page_key.key_bytes().len() + page.len();
        }
    }
    Ok(bytes as u64)
}

fn decode_item_entry(input: &mut &[u8]) -> io::Result<ItemEntry> {
    let ordinal = take_u64(input)?;
    let turn_id = read_string(input)?;
    let documents = take_u32(input)?;
    Ok(ItemEntry {
        ordinal,
        turn_id,
        documents,
    })
}

/// A decoded state row. A paged record's `state.entries` is empty until its
/// `pages` entry pages, holding `entries` entries, are read (`load_item`).
struct StoredItem {
    state: ItemState,
    pages: u32,
    entries: u32,
}

fn take_u32(input: &mut &[u8]) -> io::Result<u32> {
    if input.len() < 4 {
        return Err(invalid_data("search projection integer is truncated"));
    }
    let value = u32::from_be_bytes(
        input[..4]
            .try_into()
            .map_err(|_| invalid_data("search projection integer is truncated"))?,
    );
    *input = &input[4..];
    Ok(value)
}

fn decode_item(mut input: &[u8]) -> io::Result<StoredItem> {
    if input.len() < 3 || input[0] != FORMAT_VERSION {
        return Err(invalid_data("search item state version is unsupported"));
    }
    let kind = input[1];
    if input[2] & !(3 | ITEM_FLAG_PAGED) != 0 {
        return Err(invalid_data("search item flags are malformed"));
    }
    let oversized = input[2] & 1 != 0;
    let complete = input[2] & 2 != 0;
    let paged = input[2] & ITEM_FLAG_PAGED != 0;
    if !matches!(kind, ITEM_TURN | ITEM_ARCHIVE) {
        return Err(invalid_data("search item kind is malformed"));
    }
    input = &input[3..];
    let revision = take_u64(&mut input)?;
    let charged_bytes = take_u64(&mut input)?;
    let id = read_string(&mut input)?;
    let count = take_u32(&mut input)?;
    let mut entries = Vec::new();
    let pages = if paged {
        let pages = take_u32(&mut input)?;
        if pages == 0 {
            return Err(invalid_data("search item entry pages are malformed"));
        }
        pages
    } else {
        for _ in 0..count {
            entries.push(decode_item_entry(&mut input)?);
        }
        0
    };
    finish_decode(input)?;
    Ok(StoredItem {
        state: ItemState {
            item: ScopeItemKey { kind, id },
            revision,
            oversized,
            complete,
            charged_bytes,
            entries,
        },
        pages,
        entries: count,
    })
}

fn decode_item_entries(mut input: &[u8], entries: &mut Vec<ItemEntry>) -> io::Result<()> {
    if input.first().copied() != Some(FORMAT_VERSION) {
        return Err(invalid_data(
            "search item entry page version is unsupported",
        ));
    }
    input = &input[1..];
    while !input.is_empty() {
        entries.push(decode_item_entry(&mut input)?);
    }
    Ok(())
}

fn encode_meta(meta: &TurnMeta) -> io::Result<Vec<u8>> {
    let mut output = vec![FORMAT_VERSION];
    output.extend_from_slice(&meta.ordinal.to_be_bytes());
    output.extend_from_slice(&meta.chunk_count.to_be_bytes());
    output.extend_from_slice(&meta.bloom);
    push_string(&mut output, &meta.conversation_id)?;
    push_string(&mut output, &meta.scope)?;
    push_string(&mut output, &meta.turn_id)?;
    output.extend_from_slice(&meta.chunk_index.to_be_bytes());
    push_string(&mut output, &meta.role)?;
    push_string(&mut output, &meta.match_field)?;
    Ok(output)
}

/// Zero-allocation TurnMeta validation + bloom pre-check. Performs identical
/// framing, UTF-8, scope, and trailing-byte validation as `decode_meta` while
/// skipping all five `String` allocations when no query bloom matches.
fn meta_bloom_precheck(
    mut input: &[u8],
    expected_conversation_id: &str,
    expected_scope: &str,
    word_blooms: &[Vec<usize>],
) -> io::Result<bool> {
    if input.first().copied() != Some(FORMAT_VERSION) {
        return Err(invalid_data("search turn metadata version is unsupported"));
    }
    input = &input[1..];
    let _ordinal = take_u64(&mut input)?;
    let chunk_count = take_u16(&mut input)?;
    if usize::from(chunk_count) > MAX_SEARCH_TEXT_BYTES.div_ceil(TEXT_CHUNK_BYTES) {
        return Err(invalid_data("search chunk count exceeds its bound"));
    }
    if input.len() < BLOOM_BYTES {
        return Err(invalid_data("search turn bloom is truncated"));
    }
    let bloom: &[u8; BLOOM_BYTES] = input[..BLOOM_BYTES]
        .try_into()
        .map_err(|_| invalid_data("search turn bloom is truncated"))?;
    input = &input[BLOOM_BYTES..];
    let conversation_id = read_str(&mut input)?;
    let scope = read_str(&mut input)?;
    let _turn_id = read_str(&mut input)?;
    if input.len() < 4 {
        return Err(invalid_data("search chunk index is truncated"));
    }
    input = &input[4..];
    let _role = read_str(&mut input)?;
    let _match_field = read_str(&mut input)?;
    finish_decode(input)?;
    if conversation_id != expected_conversation_id || scope != expected_scope {
        return Err(invalid_data("search scope digest collision"));
    }
    Ok(word_blooms
        .iter()
        .any(|bits| bloom_might_contain(bloom, bits)))
}

fn decode_meta(mut input: &[u8]) -> io::Result<TurnMeta> {
    if input.first().copied() != Some(FORMAT_VERSION) {
        return Err(invalid_data("search turn metadata version is unsupported"));
    }
    input = &input[1..];
    let ordinal = take_u64(&mut input)?;
    let chunk_count = take_u16(&mut input)?;
    if usize::from(chunk_count) > MAX_SEARCH_TEXT_BYTES.div_ceil(TEXT_CHUNK_BYTES) {
        return Err(invalid_data("search chunk count exceeds its bound"));
    }
    if input.len() < BLOOM_BYTES {
        return Err(invalid_data("search turn bloom is truncated"));
    }
    let mut bloom = [0; BLOOM_BYTES];
    bloom.copy_from_slice(&input[..BLOOM_BYTES]);
    input = &input[BLOOM_BYTES..];
    let conversation_id = read_string(&mut input)?;
    let scope = read_string(&mut input)?;
    let turn_id = read_string(&mut input)?;
    if input.len() < 4 {
        return Err(invalid_data("search chunk index is truncated"));
    }
    let chunk_index = u32::from_be_bytes(
        input[..4]
            .try_into()
            .map_err(|_| invalid_data("search chunk index is truncated"))?,
    );
    input = &input[4..];
    let role = read_string(&mut input)?;
    let match_field = read_string(&mut input)?;
    finish_decode(input)?;
    Ok(TurnMeta {
        conversation_id,
        scope,
        turn_id,
        ordinal,
        chunk_count,
        bloom,
        chunk_index,
        role,
        match_field,
    })
}

// Unicode boundaries stream in constant space instead of materializing two
// O(text length) vectors for each n-gram width.
fn gram_ranges(value: &str, width: usize) -> impl Iterator<Item = (usize, usize)> + '_ {
    let starts = value.char_indices().map(|(index, _)| index);
    let ends = value
        .char_indices()
        .map(|(index, _)| index)
        .chain(std::iter::once(value.len()))
        .skip(width);
    starts.zip(ends)
}

#[derive(Clone, Copy)]
struct CachedGram {
    bytes: [u8; 12], // Three Unicode scalars, each at most four UTF-8 bytes.
    length: u8,
}

const GRAM_CACHE_ENTRIES: usize = 256;

fn visit_gram_widths_try(
    value: &str,
    widths: &[usize],
    mut consume: impl FnMut(usize, &[u8]) -> io::Result<bool>,
) -> io::Result<()> {
    // An exact, direct-mapped cache: collisions evict, never skip a distinct
    // gram. Its 3,328 stack bytes die with this chunk, regardless of text size.
    let mut cache = [CachedGram {
        bytes: [0; 12],
        length: 0,
    }; GRAM_CACHE_ENTRIES];
    for &width in widths {
        for (start, end) in gram_ranges(value, width) {
            let gram = &value.as_bytes()[start..end];
            let hash = gram.iter().fold(2_166_136_261_u32, |hash, byte| {
                (hash ^ u32::from(*byte)).wrapping_mul(16_777_619)
            });
            let slot = (hash ^ (hash >> 16)) as usize % GRAM_CACHE_ENTRIES;
            let cached = &mut cache[slot];
            if cached.length as usize == gram.len() && cached.bytes[..gram.len()] == *gram {
                continue;
            }
            cached.bytes[..gram.len()].copy_from_slice(gram);
            cached.length = gram.len() as u8;
            if !consume(width, gram)? {
                return Ok(());
            }
        }
    }
    Ok(())
}

fn visit_gram_widths(value: &str, widths: &[usize], mut consume: impl FnMut(&[u8])) {
    let _ = visit_gram_widths_try(value, widths, |_, gram| {
        consume(gram);
        Ok(true)
    });
}

fn visit_cached_grams(value: &str, consume: impl FnMut(&[u8])) {
    visit_gram_widths(value, &[2, 3], consume);
}

// The posting index also covers width-1 grams so single-character query words
// stay selective; the bloom path keeps its width-2/3 discipline.
fn visit_posting_grams(value: &str, consume: impl FnMut(&[u8])) {
    visit_gram_widths(value, &[1, 2, 3], consume);
}

fn visit_posting_grams_try(
    value: &str,
    mut consume: impl FnMut(&[u8]) -> io::Result<bool>,
) -> io::Result<()> {
    visit_gram_widths_try(value, &[1, 2, 3], |_, gram| consume(gram))
}

// Read-modify-write one conversation scope into one gram's packed
// posting list, charging the row growth against the owner budget. The first
// update that would push the owner past its budget stops emission with
// `tripped` set, and the caller durably marks the index DEGRADED so readers
// fall back to the exact full walk with complete results. Promoting a list
// to the universal marker is charged zero: the shrinkage stays reserved
// (conservative), which keeps every later removal delta-free as well.
#[allow(clippy::too_many_arguments)]
fn add_gram_posting(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    gram: &[u8; 32],
    scope_id: u64,
    base_bytes: u64,
    maximum_logical_bytes_per_owner: u64,
    gram_delta: &mut i64,
    tripped: &mut bool,
) -> io::Result<()> {
    let posting_key = key(transaction, GRAM_NAMESPACE, gram)?;
    let existing = database.entity_get(transaction, &posting_key)?;
    let had_row = existing.is_some();
    let (mut entries, present_bytes) = match existing {
        None => (Vec::new(), 0usize),
        Some(raw) => match decode_gram_list(&raw)? {
            GramList::Omni => return Ok(()),
            GramList::Entries(entries) => (entries, raw.len()),
        },
    };
    let Err(insert_at) = entries.binary_search(&scope_id) else {
        return Ok(());
    };
    let (value, value_bytes) = if entries.len() >= GRAM_LIST_MAX_ENTRIES {
        (vec![FORMAT_VERSION, 1], 2usize)
    } else {
        entries.insert(insert_at, scope_id);
        let value = encode_gram_entries(&entries)?;
        let value_bytes = value.len();
        (value, value_bytes)
    };
    // Exact telescoping: a row's lifetime charges sum to key + final value,
    // which is exactly what deleting the emptied row frees. Promoting to the
    // universal marker charges zero (the shrinkage stays reserved, and the
    // marker is terminal), so every asymmetry is conservative.
    let charge = if had_row {
        (value_bytes as i64 - present_bytes as i64).max(0) as u64
    } else {
        posting_key.key_bytes().len() as u64 + value_bytes as u64
    };
    if base_bytes
        .checked_add_signed(*gram_delta)
        .and_then(|n| n.checked_add(charge))
        .filter(|n| *n <= maximum_logical_bytes_per_owner)
        .is_none()
    {
        *tripped = true;
        return Ok(());
    }
    *gram_delta += charge as i64;
    database.entity_put(transaction, posting_key, value)?;
    Ok(())
}

// Retract one conversation scope from one gram's packed posting list.
// Universal lists stay universal (conservative false candidates), missing
// rows are tolerated (partial emission), and an emptied list row is deleted.
fn remove_gram_posting(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    gram: &[u8; 32],
    scope_id: u64,
    gram_delta: &mut i64,
) -> io::Result<()> {
    let posting_key = key(transaction, GRAM_NAMESPACE, gram)?;
    let Some(raw) = database.entity_get(transaction, &posting_key)? else {
        return Ok(());
    };
    let GramList::Entries(mut entries) = decode_gram_list(&raw)? else {
        return Ok(());
    };
    let Ok(position) = entries.binary_search(&scope_id) else {
        return Ok(());
    };
    entries.remove(position);
    let key_bytes = posting_key.key_bytes().len() as i64;
    if entries.is_empty() {
        database.entity_delete(transaction, posting_key)?;
        *gram_delta -= key_bytes + raw.len() as i64;
    } else {
        let value = encode_gram_entries(&entries)?;
        *gram_delta -= (raw.len() - value.len()) as i64;
        database.entity_put(transaction, posting_key, value)?;
    }
    Ok(())
}

// Per-append emission state: dedups gram updates inside the call, enforces
// the write bound, and records whether the conversation overflowed into an
// exclusion or the owner budget tripped into a degradation.
struct GramEmission {
    excluded: bool,
    tripped: bool,
    ops: usize,
    scope_id: Option<u64>,
    seen: std::collections::HashSet<[u8; 32]>,
}

impl GramEmission {
    fn new() -> Self {
        Self {
            excluded: false,
            tripped: false,
            ops: 0,
            scope_id: None,
            seen: std::collections::HashSet::new(),
        }
    }

    fn resolve_scope_id(
        &mut self,
        database: &AuthorityDatabase,
        transaction: &mut AuthorityTransaction,
        scope_digest: &[u8; 32],
    ) -> io::Result<u64> {
        if let Some(id) = self.scope_id {
            return Ok(id);
        }
        let id = generation_dictionary::lookup(database, transaction, scope_digest)?
            .ok_or_else(|| invalid_data("search scope dictionary assignment is missing"))?;
        self.scope_id = Some(id);
        Ok(id)
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_gram_list(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    grams: &[[u8; 32]],
    scope_digest: &[u8; 32],
    base_bytes: u64,
    maximum_logical_bytes_per_owner: u64,
    gram_delta: &mut i64,
    emission: &mut GramEmission,
    stop: &Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
) -> io::Result<()> {
    if emission.excluded || emission.tripped || grams.is_empty() {
        return Ok(());
    }
    check_search_stop(stop)?;
    let scope_id = emission.resolve_scope_id(database, transaction, scope_digest)?;
    for gram in grams {
        check_search_stop(stop)?;
        emission.ops += 1;
        if emission.ops > GRAM_APPEND_OP_CAP {
            let exclusion_key = key(transaction, GRAM_EXCLUSION_NAMESPACE, scope_digest)?;
            *gram_delta += exclusion_key.key_bytes().len() as i64;
            database.entity_put(transaction, exclusion_key, Vec::new())?;
            emission.excluded = true;
            return Ok(());
        }
        add_gram_posting(
            database,
            transaction,
            gram,
            scope_id,
            base_bytes,
            maximum_logical_bytes_per_owner,
            gram_delta,
            &mut emission.tripped,
        )?;
        if emission.tripped {
            return Ok(());
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn emit_text_grams(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    lowered: &str,
    scope_digest: &[u8; 32],
    base_bytes: u64,
    maximum_logical_bytes_per_owner: u64,
    gram_delta: &mut i64,
    emission: &mut GramEmission,
    stop: &Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
) -> io::Result<()> {
    if emission.excluded || emission.tripped {
        return Ok(());
    }
    let scope_id = emission.resolve_scope_id(database, transaction, scope_digest)?;
    visit_posting_grams_try(lowered, |raw_gram| {
        check_search_stop(stop)?;
        let gram = gram_digest(raw_gram);
        if !emission.seen.insert(gram) {
            return Ok(true);
        }
        emission.ops += 1;
        if emission.ops > GRAM_APPEND_OP_CAP {
            let exclusion_key = key(transaction, GRAM_EXCLUSION_NAMESPACE, scope_digest)?;
            *gram_delta += exclusion_key.key_bytes().len() as i64;
            database.entity_put(transaction, exclusion_key, Vec::new())?;
            emission.excluded = true;
            return Ok(false);
        }
        add_gram_posting(
            database,
            transaction,
            &gram,
            scope_id,
            base_bytes,
            maximum_logical_bytes_per_owner,
            gram_delta,
            &mut emission.tripped,
        )?;
        Ok(!emission.tripped)
    })
}

#[allow(clippy::too_many_arguments)]
fn retract_text_grams(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    lowered: &str,
    scope_digest: &[u8; 32],
    gram_delta: &mut i64,
    ops: &mut usize,
    seen: &mut std::collections::HashSet<[u8; 32]>,
    stop: &Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
) -> io::Result<()> {
    let scope_id = generation_dictionary::lookup(database, transaction, scope_digest)?
        .ok_or_else(|| invalid_data("search scope dictionary assignment is missing"))?;
    visit_posting_grams_try(lowered, |raw_gram| {
        check_search_stop(stop)?;
        if *ops >= GRAM_REMOVE_OP_CAP {
            return Ok(false);
        }
        let gram = gram_digest(raw_gram);
        if !seen.insert(gram) {
            return Ok(true);
        }
        *ops += 1;
        remove_gram_posting(database, transaction, &gram, scope_id, gram_delta)?;
        Ok(*ops < GRAM_REMOVE_OP_CAP)
    })
}

fn insert_posting_grams(lowered: &str, grams: &mut std::collections::HashSet<[u8; 32]>) {
    visit_posting_grams(lowered, |gram| {
        grams.insert(gram_digest(gram));
    });
}

#[inline]
fn bloom_set_gram(bloom: &mut [u8; BLOOM_BYTES], gram: &[u8]) {
    let hash = bloom_gram_digest(gram);
    for index in 0..BLOOM_HASHES {
        let offset = index * 2;
        let bit = u16::from_be_bytes([hash[offset], hash[offset + 1]]) as usize % (BLOOM_BYTES * 8);
        bloom[bit / 8] |= 1 << (bit % 8);
    }
}

fn bloom_add(bloom: &mut [u8; BLOOM_BYTES], value: &str) {
    visit_cached_grams(value, |gram| {
        bloom_set_gram(bloom, gram);
    });
}

fn bloom_query_bits(value: &str) -> Vec<usize> {
    let width = if value.chars().count() >= 3 { 3 } else { 2 };
    let mut bits = Vec::new();
    for (start, end) in gram_ranges(value, width) {
        let hash = bloom_gram_digest(&value.as_bytes()[start..end]);
        for index in 0..BLOOM_HASHES {
            let offset = index * 2;
            let bit =
                u16::from_be_bytes([hash[offset], hash[offset + 1]]) as usize % (BLOOM_BYTES * 8);
            bits.push(bit);
        }
    }
    bits.sort_unstable();
    bits.dedup();
    bits
}

fn bloom_might_contain(bloom: &[u8; BLOOM_BYTES], bits: &[usize]) -> bool {
    bits.iter()
        .all(|bit| bloom[bit / 8] & (1 << (bit % 8)) != 0)
}

fn usage_key(transaction: &AuthorityTransaction) -> io::Result<EntityKey> {
    key(transaction, USAGE_NAMESPACE, USAGE_KEY)
}

fn partial_count(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
) -> io::Result<u64> {
    let stored_key = key(transaction, USAGE_NAMESPACE, b"partial_conversations")?;
    match database.entity_get(transaction, &stored_key)? {
        None => Ok(0),
        Some(raw) => {
            let bytes: [u8; 8] = raw
                .try_into()
                .map_err(|_| invalid_data("search coverage counter is malformed"))?;
            Ok(u64::from_be_bytes(bytes))
        }
    }
}

fn replace_partial(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    old: bool,
    new: bool,
) -> io::Result<()> {
    if old == new {
        return Ok(());
    }
    let count = partial_count(database, transaction)?;
    let count = count
        .checked_sub(u64::from(old))
        .and_then(|n| n.checked_add(u64::from(new)))
        .ok_or_else(|| invalid_data("search coverage counter overflow"))?;
    let stored_key = key(transaction, USAGE_NAMESPACE, b"partial_conversations")?;
    database.entity_put(transaction, stored_key, count.to_be_bytes().to_vec())
}

fn read_usage(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
) -> io::Result<u64> {
    match database.entity_get(transaction, &usage_key(transaction)?)? {
        None => Ok(0),
        Some(raw) => {
            let bytes: [u8; 8] = raw
                .try_into()
                .map_err(|_| invalid_data("search projection usage is malformed"))?;
            Ok(u64::from_be_bytes(bytes))
        }
    }
}

fn write_usage(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    value: u64,
) -> io::Result<()> {
    database.entity_put(
        transaction,
        usage_key(transaction)?,
        value.to_be_bytes().to_vec(),
    )
}

fn check_search_stop(
    stop: &Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
) -> io::Result<()> {
    if stop
        .as_ref()
        .is_some_and(|stop| stop.load(std::sync::atomic::Ordering::Acquire))
    {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "search maintenance stopped before publication",
        ));
    }
    Ok(())
}

fn owner_binding_in_db(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
) -> io::Result<Vec<u8>> {
    let stored_key = key(transaction, "search_format", b"version")?;
    let value = database
        .entity_get(transaction, &stored_key)?
        .unwrap_or_default();
    Ok(value.get(2..).unwrap_or_default().to_vec())
}

fn owner_indexing_in_db(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
) -> io::Result<bool> {
    let stored_key = key(transaction, USAGE_NAMESPACE, b"indexing")?;
    Ok(database.entity_get(transaction, &stored_key)?.as_deref() != Some(&[0]))
}

fn load_text_in_db(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    meta: &TurnMeta,
) -> io::Result<String> {
    if meta.chunk_count == 1 {
        let chunk_key = turn_text_key(
            transaction,
            &meta.conversation_id,
            &meta.scope,
            meta.ordinal,
            &meta.turn_id,
            meta.chunk_index,
            0,
        )?;
        let bytes = database
            .entity_get(transaction, &chunk_key)?
            .ok_or_else(|| invalid_data("search projection text chunk is missing"))?;
        if bytes.len() > MAX_SEARCH_TEXT_BYTES {
            return Err(invalid_data("search projection text exceeds its bound"));
        }
        return String::from_utf8(bytes)
            .map_err(|_| invalid_data("search projection text is not UTF-8"));
    }
    let mut text = Vec::new();
    for chunk in 0..meta.chunk_count {
        let chunk_key = turn_text_key(
            transaction,
            &meta.conversation_id,
            &meta.scope,
            meta.ordinal,
            &meta.turn_id,
            meta.chunk_index,
            chunk,
        )?;
        let bytes = database
            .entity_get(transaction, &chunk_key)?
            .ok_or_else(|| invalid_data("search projection text chunk is missing"))?;
        text.extend_from_slice(&bytes);
        if text.len() > MAX_SEARCH_TEXT_BYTES {
            return Err(invalid_data("search projection text exceeds its bound"));
        }
    }
    String::from_utf8(text).map_err(|_| invalid_data("search projection text is not UTF-8"))
}

impl OpenTurnSearchProjection {
    pub(crate) fn install_stop(&mut self, stop: std::sync::Arc<std::sync::atomic::AtomicBool>) {
        self.stop = Some(stop);
    }
    /// Fence all owners before publishing the projection to daemon/embedded
    /// request dispatch. Maintenance validates each source binding and refreshes
    /// coverage under the projection mutex before admitting that owner. No
    /// authority scan or per-owner startup work is performed on the ready path.
    pub(crate) fn require_source_admission(&mut self, source: uuid::Uuid) {
        self.admission_source = Some(source);
        self.admitted_owners.clear();
    }

    pub(crate) fn owner_admitted(&self, tenant: u64, owner: u64) -> bool {
        self.admission_source.is_none() || self.admitted_owners.contains(&(tenant, owner))
    }

    pub(crate) fn admission_snapshot(
        &self,
    ) -> (Option<uuid::Uuid>, std::collections::BTreeSet<(u64, u64)>) {
        (self.admission_source, self.admitted_owners.clone())
    }

    /// Graceful-stop hook: merge any pending overlay deltas so search history
    /// remains retirable, then retire the WAL window without loose block spills.
    pub(crate) fn checkpoint_wal_window_for_shutdown(&mut self) -> io::Result<u64> {
        self.database.merge_entity_overlay_fully()?;
        self.database.retire_wal_window_for_stop()?;
        Ok(0)
    }

    pub(crate) fn set_wal_durability(
        &mut self,
        durability: crate::wal::WalDurability,
    ) -> io::Result<()> {
        self.database.set_wal_durability(durability)
    }

    #[cfg(test)]
    pub(crate) fn owner_indexing(&self, tenant: u64, owner: u64) -> io::Result<bool> {
        if !self.owner_admitted(tenant, owner) {
            return Ok(true);
        }
        let mut transaction = self.database.begin(tenant, owner)?;
        owner_indexing_in_db(&self.database, &mut transaction)
    }

    pub(crate) fn set_owner_indexing(
        &mut self,
        tenant: u64,
        owner: u64,
        indexing: bool,
    ) -> io::Result<()> {
        let mut transaction = self.database.begin(tenant, owner)?;
        let stored_key = key(&transaction, USAGE_NAMESPACE, b"indexing")?;
        if let Some(source) = self.admission_source {
            let format_key = key(&transaction, "search_format", b"version")?;
            let marker = self.database.entity_get(&mut transaction, &format_key)?;
            if !marker.as_ref().is_some_and(|bytes| {
                bytes.len() == 34
                    && bytes[0] == FORMAT_VERSION
                    && bytes[1] == 1
                    && bytes[2..18] == *source.as_bytes()
            }) || read_gram_state(&self.database, &mut transaction)?.is_none()
            {
                return Err(invalid_data(
                    "search source has not been prepared for this launch",
                ));
            }
        }
        let value = vec![u8::from(indexing)];
        if self
            .database
            .entity_get(&mut transaction, &stored_key)?
            .as_ref()
            == Some(&value)
        {
            self.admitted_owners.insert((tenant, owner));
            return Ok(());
        }
        self.database
            .entity_put(&mut transaction, stored_key, value)?;
        check_search_stop(&self.stop)?;
        self.database.commit(transaction)?;
        self.admitted_owners.insert((tenant, owner));
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn source_incomplete(&self, tenant: u64, owner: u64) -> io::Result<bool> {
        if !self.owner_admitted(tenant, owner) {
            return Ok(false);
        }
        let mut transaction = self.database.begin(tenant, owner)?;
        Ok(partial_count(&self.database, &mut transaction)? > 0)
    }

    /// Observe the source's current backfill generation for this owner. A
    /// backfill rebuilds every conversation: each scope built before the
    /// newest generation is rebuilt from nothing once (`diff_scope`), then
    /// diffed as usual. One small row write per new generation.
    pub(crate) fn observe_backfill_generation(
        &mut self,
        tenant: u64,
        owner: u64,
        generation: u64,
    ) -> io::Result<()> {
        if self
            .observed_rebuild_generations
            .get(&(tenant, owner))
            .is_some_and(|observed| *observed >= generation)
        {
            return Ok(());
        }
        let mut transaction = self.database.begin(tenant, owner)?;
        let observed = read_rebuild_generation(&self.database, &mut transaction)?;
        if generation > observed {
            let stored_key = key(&transaction, "search_format", REBUILD_KEY)?;
            self.database.entity_put(
                &mut transaction,
                stored_key,
                generation.to_be_bytes().to_vec(),
            )?;
            check_search_stop(&self.stop)?;
            self.database.commit(transaction)?;
        }
        self.observed_rebuild_generations
            .insert((tenant, owner), generation.max(observed));
        Ok(())
    }
    /// Reset only this owner's disposable projection on a source/activation
    /// mismatch. Pending tokens survive retries; acknowledged tokens are reusable
    /// only while the authority still names them as its active queue consumer.
    /// Returns (activation, needs_authority_acknowledgement).
    pub(crate) fn prepare_owner(
        &mut self,
        tenant: u64,
        owner: u64,
        source: uuid::Uuid,
        authority_activation: Option<uuid::Uuid>,
    ) -> io::Result<(uuid::Uuid, bool)> {
        let mut transaction = self.database.begin(tenant, owner)?;
        let format_key = key(&transaction, "search_format", b"version")?;
        match self.database.entity_get(&mut transaction, &format_key)? {
            Some(bytes)
                if bytes.len() == 34
                    && bytes[0] == FORMAT_VERSION
                    && bytes[2..18] == *source.as_bytes() =>
            {
                // A marker without gram-index state predates the posting
                // index: fall through to the same versioned wipe so the next
                // backfill rebuilds every conversation with postings.
                if read_gram_state(&self.database, &mut transaction)?.is_some() {
                    let activation = uuid::Uuid::from_slice(&bytes[18..])
                        .map_err(|_| invalid_data("invalid search activation"))?;
                    match bytes[1] {
                        0 => return Ok((activation, true)),
                        1 if authority_activation == Some(activation) => {
                            return Ok((activation, false));
                        }
                        1 => {} // Another projection consumed shared dirty work: fence this one.
                        _ => return Err(invalid_data("invalid search format state")),
                    }
                }
            }
            // Earlier formats and legacy UUID-only markers cannot prove
            // queue-consumer continuity; both take the versioned wipe.
            Some(bytes)
                if [18, 34].contains(&bytes.len())
                    && (FIRST_MARKER_FORMAT_VERSION..=FORMAT_VERSION).contains(&bytes[0])
                    && bytes[1] <= 1 => {}
            Some(_) => return Err(invalid_data("unsupported search projection format marker")),
            None => {}
        }
        self.admitted_owners.remove(&(tenant, owner));
        let activation = uuid::Uuid::new_v4();
        for namespace in [
            HEADER_NAMESPACE,
            ACTIVE_NAMESPACE,
            BUILD_NAMESPACE,
            TURN_META_NAMESPACE,
            TURN_TEXT_NAMESPACE,
            ITEM_NAMESPACE,
            ITEM_ENTRIES_NAMESPACE,
            USAGE_NAMESPACE,
            GRAM_NAMESPACE,
            GRAM_EXCLUSION_NAMESPACE,
            generation_dictionary::NAMESPACE,
        ] {
            let (start, end) = EntityKey::prefix_range(tenant, owner, namespace, b"")?;
            self.database
                .entity_retire_range(&mut transaction, &start, &end)?;
        }
        self.database.entity_put(
            &mut transaction,
            format_key,
            [
                &[FORMAT_VERSION, 0],
                source.as_bytes().as_slice(),
                activation.as_bytes().as_slice(),
            ]
            .concat(),
        )?;
        let gram_key = gram_state_key(&transaction)?;
        self.database
            .entity_put(&mut transaction, gram_key, vec![GRAM_STATE_BUILDING])?;
        // Backfill generations count per source activation: the new source's
        // counter is unrelated to anything observed before this wipe.
        let rebuild_key = key(&transaction, "search_format", REBUILD_KEY)?;
        self.database.entity_delete(&mut transaction, rebuild_key)?;
        check_search_stop(&self.stop)?;
        self.database.commit(transaction)?;
        self.observed_rebuild_generations.remove(&(tenant, owner));
        Ok((activation, true))
    }

    #[cfg(test)]
    pub(crate) fn set_format_marker_version_for_test(
        &mut self,
        tenant: u64,
        owner: u64,
        version: u8,
    ) -> io::Result<()> {
        let mut transaction = self.database.begin(tenant, owner)?;
        let format_key = key(&transaction, "search_format", b"version")?;
        let mut marker = self
            .database
            .entity_get(&mut transaction, &format_key)?
            .ok_or_else(|| invalid_input("search format marker is absent"))?;
        marker[0] = version;
        self.database
            .entity_put(&mut transaction, format_key, marker)?;
        self.database.commit(transaction)?;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn gram_index_state_for_test(
        &self,
        tenant: u64,
        owner: u64,
    ) -> io::Result<Option<u8>> {
        let mut transaction = self.database.begin(tenant, owner)?;
        read_gram_state(&self.database, &mut transaction)
    }

    /// Publish the posting index once the first complete backfill has drained.
    /// Only the BUILDING state advances; a DEGRADED index stays degraded until
    /// the next versioned wipe, and a legacy owner without state is untouched
    /// (its prepare_owner wipe writes BUILDING first).
    pub(crate) fn mark_gram_index_ready(&mut self, tenant: u64, owner: u64) -> io::Result<()> {
        let mut transaction = self.database.begin(tenant, owner)?;
        if read_gram_state(&self.database, &mut transaction)? == Some(GRAM_STATE_BUILDING) {
            let stored_key = gram_state_key(&transaction)?;
            self.database
                .entity_put(&mut transaction, stored_key, vec![GRAM_STATE_READY])?;
            check_search_stop(&self.stop)?;
            self.database.commit(transaction)?;
        }
        Ok(())
    }

    pub(crate) fn acknowledge_owner_backfill(
        &mut self,
        tenant: u64,
        owner: u64,
        source: uuid::Uuid,
        activation: uuid::Uuid,
    ) -> io::Result<()> {
        let mut transaction = self.database.begin(tenant, owner)?;
        let format_key = key(&transaction, "search_format", b"version")?;
        let mut marker = self
            .database
            .entity_get(&mut transaction, &format_key)?
            .ok_or_else(|| invalid_data("search activation was not prepared"))?;
        if marker.len() != 34
            || marker[0] != FORMAT_VERSION
            || marker[1] > 1
            || marker[2..18] != *source.as_bytes()
            || marker[18..] != *activation.as_bytes()
        {
            return Err(invalid_data("search activation acknowledgement is stale"));
        }
        marker[1] = 1;
        self.database
            .entity_put(&mut transaction, format_key, marker)?;
        check_search_stop(&self.stop)?;
        self.database.commit(transaction)?;
        Ok(())
    }

    pub fn initialize(data_dir: &Path, maximum_logical_bytes_per_owner: u64) -> io::Result<Self> {
        if maximum_logical_bytes_per_owner == 0 {
            return Err(invalid_input("search projection budget must be positive"));
        }
        Ok(Self {
            database: AuthorityDatabase::initialize(data_dir)?,
            maximum_logical_bytes_per_owner,
            admission_source: None,
            admitted_owners: std::collections::BTreeSet::new(),
            observed_rebuild_generations: std::collections::BTreeMap::new(),
            stop: None,
        })
    }

    pub fn open(data_dir: &Path, maximum_logical_bytes_per_owner: u64) -> io::Result<Self> {
        Self::open_until(data_dir, maximum_logical_bytes_per_owner, &|| false)
    }

    pub(crate) fn open_until(
        data_dir: &Path,
        maximum_logical_bytes_per_owner: u64,
        should_stop: &dyn Fn() -> bool,
    ) -> io::Result<Self> {
        if maximum_logical_bytes_per_owner == 0 {
            return Err(invalid_input("search projection budget must be positive"));
        }
        Ok(Self {
            database: recovery::open_until(data_dir, should_stop).map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!("search projection startup failed: {error}"),
                )
            })?,
            maximum_logical_bytes_per_owner,
            admission_source: None,
            admitted_owners: std::collections::BTreeSet::new(),
            observed_rebuild_generations: std::collections::BTreeMap::new(),
            stop: None,
        })
    }

    pub fn initialize_with_vfs(
        data_dir: &Path,
        vfs: Arc<dyn Vfs>,
        maximum_logical_bytes_per_owner: u64,
    ) -> io::Result<Self> {
        if maximum_logical_bytes_per_owner == 0 {
            return Err(invalid_input("search projection budget must be positive"));
        }
        Ok(Self {
            database: AuthorityDatabase::initialize_with_vfs(data_dir, vfs)?,
            maximum_logical_bytes_per_owner,
            admission_source: None,
            admitted_owners: std::collections::BTreeSet::new(),
            observed_rebuild_generations: std::collections::BTreeMap::new(),
            stop: None,
        })
    }

    pub fn open_with_vfs(
        data_dir: &Path,
        vfs: Arc<dyn Vfs>,
        maximum_logical_bytes_per_owner: u64,
    ) -> io::Result<Self> {
        Self::open_with_vfs_until(data_dir, vfs, maximum_logical_bytes_per_owner, &|| false)
    }

    pub(crate) fn open_with_vfs_until(
        data_dir: &Path,
        vfs: Arc<dyn Vfs>,
        maximum_logical_bytes_per_owner: u64,
        should_stop: &dyn Fn() -> bool,
    ) -> io::Result<Self> {
        if maximum_logical_bytes_per_owner == 0 {
            return Err(invalid_input("search projection budget must be positive"));
        }
        Ok(Self {
            database: AuthorityDatabase::open_with_vfs_until(data_dir, vfs, should_stop)?,
            maximum_logical_bytes_per_owner,
            admission_source: None,
            admitted_owners: std::collections::BTreeSet::new(),
            observed_rebuild_generations: std::collections::BTreeMap::new(),
            stop: None,
        })
    }

    /// The conversation's scope header and whether it is published.
    fn current_scope(
        &self,
        transaction: &mut AuthorityTransaction,
        conversation_id: &str,
    ) -> io::Result<Option<(Header, bool)>> {
        for (stored_key, published) in [
            (active_key(transaction, conversation_id)?, true),
            (build_key(transaction, conversation_id)?, false),
        ] {
            if let Some(raw) = self.database.entity_get(transaction, &stored_key)? {
                let header = decode_header(&raw)?;
                if header.conversation_id != conversation_id {
                    return Err(invalid_data("search scope header digest collision"));
                }
                return Ok(Some((header, published)));
            }
        }
        Ok(None)
    }

    /// Gram emission for one scope write: none while the owner index is
    /// DEGRADED or the scope is excluded from the posting index.
    fn scope_emission(
        &self,
        transaction: &mut AuthorityTransaction,
        scope_digest: &[u8; 32],
    ) -> io::Result<GramEmission> {
        let mut emission = GramEmission::new();
        if read_gram_state(&self.database, transaction)? == Some(GRAM_STATE_DEGRADED) {
            emission.excluded = true;
        } else {
            let exclusion_key = key(transaction, GRAM_EXCLUSION_NAMESPACE, scope_digest)?;
            emission.excluded = self
                .database
                .entity_get(transaction, &exclusion_key)?
                .is_some();
        }
        Ok(emission)
    }

    /// The conversation's scope for a write, staging a new unpublished one
    /// (header, posting dictionary entry, title and identity postings) when
    /// the conversation has none. `usage` and `gram_delta` receive the charges.
    fn scope_for_write(
        &self,
        transaction: &mut AuthorityTransaction,
        conversation_id: &str,
        title: &str,
        usage: &mut u64,
        gram_delta: &mut i64,
    ) -> io::Result<(Header, bool, [u8; 32], GramEmission)> {
        if let Some((header, published)) = self.current_scope(transaction, conversation_id)? {
            let digest = scope_digest(conversation_id, &header.scope);
            let emission = self.scope_emission(transaction, &digest)?;
            return Ok((header, published, digest, emission));
        }
        // A scope built from nothing satisfies every rebuild observed so far.
        let built_generation = read_rebuild_generation(&self.database, transaction)?;
        let mut header = Header {
            conversation_id: conversation_id.to_owned(),
            scope: uuid::Uuid::new_v4().simple().to_string(),
            revision: 0,
            updated_at_ms: 0,
            title: title.to_owned(),
            item_bytes: 0,
            incomplete_items: 0,
            chunk_count: 0,
            built_generation,
            bloom: [0; BLOOM_BYTES],
        };
        let lowered_id = conversation_id.to_lowercase();
        let lowered_title = title.to_lowercase();
        bloom_add(&mut header.bloom, &lowered_id);
        bloom_add(&mut header.bloom, &lowered_title);
        *usage = usage
            .checked_add(header_charge(&header)?)
            .filter(|n| *n <= self.maximum_logical_bytes_per_owner)
            .ok_or_else(|| {
                crate::resource_exhaustion::domain_bound(
                    "search header exceeds its resource budget",
                )
            })?;
        let digest = scope_digest(conversation_id, &header.scope);
        let (scope_id, dictionary_bytes) = generation_dictionary::allocate(
            &self.database,
            transaction,
            &digest,
            self.maximum_logical_bytes_per_owner - *usage,
        )?;
        *usage = usage.checked_add(dictionary_bytes).ok_or_else(|| {
            crate::resource_exhaustion::accounting_overflow("search dictionary usage overflow")
        })?;
        let mut emission = self.scope_emission(transaction, &digest)?;
        emission.scope_id = Some(scope_id);
        for lowered in [lowered_title, lowered_id] {
            emit_text_grams(
                &self.database,
                transaction,
                &lowered,
                &digest,
                *usage,
                self.maximum_logical_bytes_per_owner,
                gram_delta,
                &mut emission,
                &self.stop,
            )?;
        }
        Ok((header, false, digest, emission))
    }

    /// Persist a scope header after a write. A published scope rewrites its
    /// ordered row (same order key) and its active row; an unpublished one its
    /// build row. The revision always advances so continuations restart.
    fn store_scope_header(
        &self,
        transaction: &mut AuthorityTransaction,
        header: &mut Header,
        published: bool,
    ) -> io::Result<()> {
        header.revision = header
            .revision
            .checked_add(1)
            .ok_or_else(|| invalid_data("search scope revision overflow"))?;
        let encoded = encode_header(header)?;
        if published {
            let ordered = header_key(transaction, header.updated_at_ms, &header.conversation_id)?;
            self.database
                .entity_put(transaction, ordered, encoded.clone())?;
            let active = active_key(transaction, &header.conversation_id)?;
            self.database.entity_put(transaction, active, encoded)?;
        } else {
            let build = build_key(transaction, &header.conversation_id)?;
            self.database.entity_put(transaction, build, encoded)?;
        }
        Ok(())
    }

    fn load_item(
        &self,
        transaction: &mut AuthorityTransaction,
        header: &Header,
        item: &ScopeItemKey,
    ) -> io::Result<Option<ItemState>> {
        let stored_key = item_key(transaction, &header.conversation_id, &header.scope, item)?;
        let Some(raw) = self.database.entity_get(transaction, &stored_key)? else {
            return Ok(None);
        };
        let StoredItem {
            mut state,
            pages,
            entries,
        } = decode_item(&raw)?;
        if &state.item != item {
            return Err(invalid_data("search item digest collision"));
        }
        for page in 0..pages {
            let page_key = item_entries_key(
                transaction,
                &header.conversation_id,
                &header.scope,
                item,
                page,
            )?;
            let raw = self
                .database
                .entity_get(transaction, &page_key)?
                .ok_or_else(|| invalid_data("search item entry page is missing"))?;
            decode_item_entries(&raw, &mut state.entries)?;
        }
        if state.entries.len() != entries as usize {
            return Err(invalid_data("search item entry count is malformed"));
        }
        Ok(Some(state))
    }

    /// Store an item record's state row and entry pages. Pages only grow in
    /// number (`encode_item`), so no earlier page is left behind.
    fn store_item(
        &self,
        transaction: &mut AuthorityTransaction,
        header: &Header,
        rows: ItemRows,
        item: &ScopeItemKey,
    ) -> io::Result<()> {
        let stored_key = item_key(transaction, &header.conversation_id, &header.scope, item)?;
        self.database
            .entity_put(transaction, stored_key, rows.state)?;
        for (page, value) in rows.pages.into_iter().enumerate() {
            let page_key = item_entries_key(
                transaction,
                &header.conversation_id,
                &header.scope,
                item,
                page as u32,
            )?;
            self.database.entity_put(transaction, page_key, value)?;
        }
        Ok(())
    }

    /// The items a scope must retract and the source items it must read so
    /// that it equals the source: `turns` maps every live Turn of the
    /// conversation to its projection revision, `archives` lists its retained
    /// archives. A recorded item whose revision differs, whose source is gone
    /// or whose write did not complete is retracted (and read again when the
    /// source still has it); a recorded item at the source's revision costs
    /// nothing. Pending and running Turns are never recorded, so they are
    /// always read again. A scope built before the newest explicit backfill
    /// is rebuilt: every recorded item is retracted and every source item
    /// read (`ScopeDiff::rebuild`). Read-only.
    /// O(Δ) incremental counterpart to `diff_scope` when the authority recorded
    /// exact per-turn dirty hints and no structural deletion/compaction/archive
    /// or title change occurred. Point-reads only the hinted turns in
    /// `ITEM_NAMESPACE` instead of scanning all turns and items. Returns `None`
    /// when a full scope diff/rebuild is required.
    pub(crate) fn try_incremental_diff_scope(
        &self,
        tenant_id: u64,
        owner_user_id: u64,
        conversation_id: &str,
        title: &str,
        dirty_turns: &std::collections::BTreeMap<String, u64>,
    ) -> io::Result<Option<ScopeDiff>> {
        let mut transaction = self.database.begin(tenant_id, owner_user_id)?;
        let Some((header, _)) = self.current_scope(&mut transaction, conversation_id)? else {
            return Ok(None);
        };
        if header.built_generation < read_rebuild_generation(&self.database, &mut transaction)?
            || header.title != title
        {
            return Ok(None);
        }
        let mut retract = Vec::new();
        let mut turns = Vec::new();
        for (turn_id, revision) in dirty_turns {
            let item = ScopeItemKey::turn(turn_id);
            let stored_key = item_key(&transaction, &header.conversation_id, &header.scope, &item)?;
            match self.database.entity_get(&mut transaction, &stored_key)? {
                Some(raw) => {
                    let state = decode_item(&raw)?.state;
                    if state.complete && state.revision == *revision {
                        continue;
                    }
                    retract.push(state.item);
                    turns.push((turn_id.clone(), *revision));
                }
                None => {
                    turns.push((turn_id.clone(), *revision));
                }
            }
        }
        Ok(Some(ScopeDiff {
            retract,
            turns,
            archives: Vec::new(),
            rebuild: false,
        }))
    }

    pub(crate) fn diff_scope(
        &self,
        tenant_id: u64,
        owner_user_id: u64,
        conversation_id: &str,
        turns: &std::collections::BTreeMap<String, u64>,
        archives: &[String],
    ) -> io::Result<ScopeDiff> {
        let mut transaction = self.database.begin(tenant_id, owner_user_id)?;
        let mut unread_turns: std::collections::BTreeMap<&str, u64> = turns
            .iter()
            .map(|(turn_id, revision)| (turn_id.as_str(), *revision))
            .collect();
        let mut unread_archives: std::collections::BTreeSet<&str> =
            archives.iter().map(String::as_str).collect();
        let mut retract = Vec::new();
        let mut rebuild = false;
        if let Some((header, _)) = self.current_scope(&mut transaction, conversation_id)? {
            rebuild = header.built_generation
                < read_rebuild_generation(&self.database, &mut transaction)?;
            let (mut start, end) =
                scope_range(&transaction, ITEM_NAMESPACE, conversation_id, &header.scope)?;
            loop {
                let rows =
                    self.database
                        .entity_scan(&mut transaction, &start, &end, ITEM_SCAN_BATCH)?;
                for (_, raw) in &rows {
                    let state = decode_item(raw)?.state;
                    let current = !rebuild
                        && state.complete
                        && match state.item.kind {
                            ITEM_TURN => {
                                unread_turns.get(state.item.id.as_str()) == Some(&state.revision)
                            }
                            _ => unread_archives.contains(state.item.id.as_str()),
                        };
                    if !current {
                        retract.push(state.item);
                    } else if state.item.kind == ITEM_TURN {
                        unread_turns.remove(state.item.id.as_str());
                    } else {
                        unread_archives.remove(state.item.id.as_str());
                    }
                }
                if rows.len() < ITEM_SCAN_BATCH {
                    break;
                }
                let Some((last_key, _)) = rows.last() else {
                    break;
                };
                let mut next = last_key.key_bytes().to_vec();
                next.push(0);
                start = key(&transaction, ITEM_NAMESPACE, &next)?;
            }
        }
        Ok(ScopeDiff {
            retract,
            turns: unread_turns
                .into_iter()
                .map(|(turn_id, revision)| (turn_id.to_owned(), revision))
                .collect(),
            archives: unread_archives.into_iter().map(str::to_owned).collect(),
            rebuild,
        })
    }

    /// Index items into the conversation's scope in one transaction, staging a
    /// new unpublished scope (with `title`) when absent. Each item must be
    /// absent or an incomplete same-revision record; changed/interrupted items
    /// are retracted first (`diff_scope`). At most SOURCE_PAGE_ROWS documents
    /// per call keep every transaction within engine write bounds.
    pub(crate) fn index_scope_items(
        &mut self,
        tenant_id: u64,
        owner_user_id: u64,
        conversation_id: &str,
        title: &str,
        items: &[ScopeItem<'_>],
    ) -> io::Result<()> {
        validate_identity(
            conversation_id,
            "invalid search conversation ID",
            MAX_ID_BYTES,
        )?;
        let documents: usize = items
            .iter()
            .map(|item| match &item.content {
                ScopeItemContent::Documents { documents, .. } => documents.len(),
                _ => 0,
            })
            .sum();
        if documents > SOURCE_PAGE_ROWS {
            return Err(invalid_input(
                "search projection page exceeds eight documents",
            ));
        }
        if items.is_empty() {
            return Ok(());
        }
        let mut transaction = self.database.begin(tenant_id, owner_user_id)?;
        let mut usage = read_usage(&self.database, &mut transaction)?;
        let mut gram_delta = 0i64;
        let (mut header, published, digest, mut emission) = self.scope_for_write(
            &mut transaction,
            conversation_id,
            title,
            &mut usage,
            &mut gram_delta,
        )?;
        let was_incomplete = header.source_incomplete();
        let mut added_bytes = 0u64;
        for item in items {
            check_search_stop(&self.stop)?;
            self.write_item(
                &mut transaction,
                &mut header,
                &digest,
                item,
                usage,
                &mut added_bytes,
                &mut gram_delta,
                &mut emission,
            )?;
        }
        if emission.tripped {
            let stored_key = gram_state_key(&transaction)?;
            self.database
                .entity_put(&mut transaction, stored_key, vec![GRAM_STATE_DEGRADED])?;
        }
        let next_usage = usage
            .checked_add(added_bytes)
            .and_then(|n| n.checked_add_signed(gram_delta))
            .filter(|value| *value <= self.maximum_logical_bytes_per_owner)
            .ok_or_else(|| {
                crate::resource_exhaustion::capacity_quota(
                    "conversation search projection reached its resource budget",
                )
            })?;
        if published {
            replace_partial(
                &self.database,
                &mut transaction,
                was_incomplete,
                header.source_incomplete(),
            )?;
        }
        self.store_scope_header(&mut transaction, &mut header, published)?;
        write_usage(&self.database, &mut transaction, next_usage)?;
        check_search_stop(&self.stop)?;
        self.database.commit(transaction)?;
        Ok(())
    }

    /// Write one item's documents (rows, header bloom and count, postings)
    /// and its state row, charging `added_bytes` exactly.
    #[allow(clippy::too_many_arguments)]
    fn write_item(
        &self,
        transaction: &mut AuthorityTransaction,
        header: &mut Header,
        digest: &[u8; 32],
        item: &ScopeItem<'_>,
        usage: u64,
        added_bytes: &mut u64,
        gram_delta: &mut i64,
        emission: &mut GramEmission,
    ) -> io::Result<()> {
        validate_identity(&item.key.id, "invalid search item ID", MAX_ID_BYTES)?;
        let (conversation_id, scope) = (header.conversation_id.clone(), header.scope.clone());
        let record_bytes = |transaction: &AuthorityTransaction, state: &ItemState| {
            item_rows_bytes(
                transaction,
                &conversation_id,
                &scope,
                item.key,
                &encode_item(state)?,
            )
        };
        let mut state = match self.load_item(transaction, header, item.key)? {
            Some(state) if !state.complete && state.revision == item.revision => state,
            Some(_) => return Err(invalid_input("search scope item is already recorded")),
            None => ItemState {
                item: item.key.clone(),
                revision: item.revision,
                oversized: false,
                complete: false,
                charged_bytes: 0,
                entries: Vec::new(),
            },
        };
        let previous_charge = state.charged_bytes;
        // The charge covers the item's rows and its own record rows; the
        // record only grows, and its fixed-width charge field never changes
        // size.
        let previous_rows = if previous_charge == 0 {
            0
        } else {
            let previous_state_bytes = record_bytes(transaction, &state)?;
            previous_charge
                .checked_sub(previous_state_bytes)
                .ok_or_else(|| invalid_data("search item charge is malformed"))?
        };
        let mut row_bytes = 0u64;
        let (mut encoded_rows, state_bytes) = match &item.content {
            ScopeItemContent::Hidden => {
                state.complete = true;
                let rows = encode_item(&state)?;
                let state_bytes =
                    item_rows_bytes(transaction, &conversation_id, &scope, item.key, &rows)?;
                (rows, state_bytes)
            }
            ScopeItemContent::Oversized => {
                state.oversized = true;
                state.complete = true;
                header.incomplete_items = header
                    .incomplete_items
                    .checked_add(1)
                    .ok_or_else(|| invalid_data("search coverage count overflow"))?;
                let rows = encode_item(&state)?;
                let state_bytes =
                    item_rows_bytes(transaction, &conversation_id, &scope, item.key, &rows)?;
                (rows, state_bytes)
            }
            ScopeItemContent::Documents { documents, last } => {
                // The state row's final size is known before any document is
                // written; postings are emitted against the budget it leaves.
                for document in documents.iter() {
                    if item.key.kind == ITEM_TURN && document.turn_id != item.key.id {
                        return Err(invalid_input("search document does not belong to its Turn"));
                    }
                    match state.entries.last_mut() {
                        Some(entry)
                            if entry.ordinal == document.ordinal
                                && entry.turn_id == document.turn_id =>
                        {
                            entry.documents = entry.documents.checked_add(1).ok_or_else(|| {
                                invalid_data("search item document count overflow")
                            })?;
                        }
                        _ => {
                            if state.entries.iter().any(|entry| {
                                entry.ordinal == document.ordinal
                                    && entry.turn_id == document.turn_id
                            }) {
                                return Err(invalid_input("search item documents are not grouped"));
                            }
                            state.entries.push(ItemEntry {
                                ordinal: document.ordinal,
                                turn_id: document.turn_id.clone(),
                                documents: 1,
                            });
                        }
                    }
                }
                state.complete = *last;
                let rows = encode_item(&state)?;
                let state_bytes =
                    item_rows_bytes(transaction, &conversation_id, &scope, item.key, &rows)?;
                let state_growth = state_bytes
                    .checked_sub(previous_charge.saturating_sub(previous_rows))
                    .ok_or_else(|| invalid_data("search item state shrank"))?;
                for document in documents.iter() {
                    check_search_stop(&self.stop)?;
                    let base = usage
                        .checked_add(*added_bytes)
                        .and_then(|n| n.checked_add(state_growth))
                        .and_then(|n| n.checked_add(row_bytes))
                        .ok_or_else(|| {
                            crate::resource_exhaustion::accounting_overflow(
                                "search projection usage overflow",
                            )
                        })?;
                    row_bytes = row_bytes
                        .checked_add(self.write_document(
                            transaction,
                            header,
                            digest,
                            document,
                            base,
                            gram_delta,
                            emission,
                        )?)
                        .ok_or_else(|| {
                            crate::resource_exhaustion::accounting_overflow(
                                "search projection usage overflow",
                            )
                        })?;
                }
                (rows, state_bytes)
            }
        };
        state.charged_bytes = previous_rows
            .checked_add(row_bytes)
            .and_then(|n| n.checked_add(state_bytes))
            .ok_or_else(|| invalid_data("search item usage overflow"))?;
        let delta = state
            .charged_bytes
            .checked_sub(previous_charge)
            .ok_or_else(|| invalid_data("search item charge shrank"))?;
        // Patch the fixed-width `charged_bytes` field at bytes [11..19] in place
        // (format: version[1] + kind[1] + flags[1] + revision[8] + charged_bytes[8]),
        // avoiding two redundant full item-entry re-encodes.
        encoded_rows.state[11..19].copy_from_slice(&state.charged_bytes.to_be_bytes());
        debug_assert_eq!(encoded_rows, encode_item(&state)?);
        self.store_item(transaction, header, encoded_rows, item.key)?;
        header.item_bytes = header
            .item_bytes
            .checked_add(delta)
            .ok_or_else(|| invalid_data("search item usage overflow"))?;
        *added_bytes = added_bytes
            .checked_add(delta)
            .ok_or_else(|| invalid_data("search item usage overflow"))?;
        Ok(())
    }

    /// Write one chunk document's meta and text rows, fold its bloom into the
    /// header and emit its postings. Returns the row bytes it added.
    #[allow(clippy::too_many_arguments)]
    fn write_document(
        &self,
        transaction: &mut AuthorityTransaction,
        header: &mut Header,
        digest: &[u8; 32],
        document: &TurnSearchDocument,
        usage: u64,
        gram_delta: &mut i64,
        emission: &mut GramEmission,
    ) -> io::Result<u64> {
        validate_identity(&document.turn_id, "invalid search turn ID", MAX_ID_BYTES)?;
        if document.search_text.len() > MAX_SEARCH_TEXT_BYTES
            || document.search_text.chars().count() > CHUNK_CHARACTERS
            || !matches!(document.role.as_str(), "user" | "assistant")
            || !matches!(
                document.match_field.as_str(),
                "content" | "thinking" | "originalContent" | "translatedContent"
            )
        {
            return Err(invalid_input("invalid bounded search chunk"));
        }
        let meta_key = turn_meta_key(
            transaction,
            &header.conversation_id,
            &header.scope,
            document.ordinal,
            &document.turn_id,
            document.chunk_index,
        )?;
        if self.database.entity_get(transaction, &meta_key)?.is_some() {
            return Err(invalid_input("search projection page repeats a turn"));
        }
        let lowered = document.search_text.to_lowercase();
        let mut bloom = [0; BLOOM_BYTES];
        let mut pending_grams: Vec<[u8; 32]> = Vec::new();
        let collect_postings = !emission.excluded && !emission.tripped;
        let max_new_grams = (GRAM_APPEND_OP_CAP + 1).saturating_sub(emission.ops);
        // Single fused pass over widths [1, 2, 3]: populate chunk bloom (widths 2/3)
        // and collect unique unseen posting gram digests inline up to the append cap.
        visit_gram_widths_try(&lowered, &[1, 2, 3], |width, gram| {
            if width >= 2 {
                bloom_set_gram(&mut bloom, gram);
            }
            if collect_postings && pending_grams.len() < max_new_grams {
                let digest = gram_digest(gram);
                if emission.seen.insert(digest) {
                    pending_grams.push(digest);
                }
            }
            Ok(true)
        })?;
        for (target, source) in header.bloom.iter_mut().zip(bloom) {
            *target |= source;
        }
        header.chunk_count = header
            .chunk_count
            .checked_add(1)
            .ok_or_else(|| invalid_data("search chunk count overflow"))?;
        let chunks: Vec<&[u8]> = document
            .search_text
            .as_bytes()
            .chunks(TEXT_CHUNK_BYTES)
            .collect();
        let chunk_count = u16::try_from(chunks.len())
            .map_err(|_| invalid_input("search text has too many chunks"))?;
        let meta = TurnMeta {
            conversation_id: header.conversation_id.clone(),
            scope: header.scope.clone(),
            turn_id: document.turn_id.clone(),
            ordinal: document.ordinal,
            chunk_count,
            bloom,
            chunk_index: document.chunk_index,
            role: document.role.clone(),
            match_field: document.match_field.clone(),
        };
        let meta_bytes = encode_meta(&meta)?;
        let mut added = (meta_key.key_bytes().len() + meta_bytes.len()) as u64;
        self.database
            .entity_put(transaction, meta_key, meta_bytes)?;
        for (index, chunk) in chunks.into_iter().enumerate() {
            let chunk_key = turn_text_key(
                transaction,
                &header.conversation_id,
                &header.scope,
                document.ordinal,
                &document.turn_id,
                document.chunk_index,
                index as u16,
            )?;
            added += (chunk_key.key_bytes().len() + chunk.len()) as u64;
            self.database
                .entity_put(transaction, chunk_key, chunk.to_vec())?;
        }
        emit_gram_list(
            &self.database,
            transaction,
            &pending_grams,
            digest,
            usage.checked_add(added).ok_or_else(|| {
                crate::resource_exhaustion::accounting_overflow("search projection usage overflow")
            })?,
            self.maximum_logical_bytes_per_owner,
            gram_delta,
            emission,
            &self.stop,
        )?;
        Ok(added)
    }

    /// Retract items from the conversation's scope and apply a title change,
    /// in one transaction. Postings stay exact: grams of the retracted text
    /// (and of a replaced title) that no remaining text, the title or the
    /// conversation ID still emits leave the scope's posting lists, and the
    /// header bloom is rebuilt from what remains. The remaining grams and the
    /// exact rows to delete come from a read snapshot taken under this same
    /// exclusive call, so the write transaction reads only rows it changes;
    /// rows go as point deletes, which no per-transaction range-retirement
    /// bound limits however many items a compaction or rebuild retracts.
    /// Returns the logical bytes retracted.
    pub(crate) fn retract_scope_items(
        &mut self,
        tenant_id: u64,
        owner_user_id: u64,
        conversation_id: &str,
        items: &[ScopeItemKey],
        title: &str,
        rebuild: bool,
    ) -> io::Result<u64> {
        validate_identity(
            conversation_id,
            "invalid search conversation ID",
            MAX_ID_BYTES,
        )?;
        let mut snapshot = self.database.begin(tenant_id, owner_user_id)?;
        let Some((header, _)) = self.current_scope(&mut snapshot, conversation_id)? else {
            return Ok(0);
        };
        let retitle = header.title != title;
        if items.is_empty() && !retitle && !rebuild {
            return Ok(0);
        }
        let mut states = Vec::with_capacity(items.len());
        let mut retracted_pairs = std::collections::HashSet::new();
        let mut removed_grams = std::collections::HashSet::new();
        let mut doomed_rows = Vec::new();
        for item in items {
            let state = self
                .load_item(&mut snapshot, &header, item)?
                .ok_or_else(|| invalid_input("search scope item is not recorded"))?;
            for entry in &state.entries {
                retracted_pairs.insert((entry.ordinal, entry.turn_id.clone()));
                let prefix = turn_meta_prefix(
                    conversation_id,
                    &header.scope,
                    entry.ordinal,
                    &entry.turn_id,
                );
                self.visit_scope_metas(&mut snapshot, &prefix, |projection, transaction, meta| {
                    let text = projection.load_text(transaction, &meta)?;
                    insert_posting_grams(&text.to_lowercase(), &mut removed_grams);
                    doomed_rows.push(turn_meta_key(
                        transaction,
                        &meta.conversation_id,
                        &meta.scope,
                        meta.ordinal,
                        &meta.turn_id,
                        meta.chunk_index,
                    )?);
                    for chunk in 0..meta.chunk_count {
                        doomed_rows.push(turn_text_key(
                            transaction,
                            &meta.conversation_id,
                            &meta.scope,
                            meta.ordinal,
                            &meta.turn_id,
                            meta.chunk_index,
                            chunk,
                        )?);
                    }
                    Ok(())
                })?;
            }
            states.push(state);
        }
        if retitle {
            insert_posting_grams(&header.title.to_lowercase(), &mut removed_grams);
        }
        let mut rebuilt_bloom = None;
        let mut vanished = Vec::new();
        // An excluded scope whose remaining grams fit one emission is posted
        // in full again and leaves the exclusion set.
        let mut reinclude = None;
        if !removed_grams.is_empty() {
            let mut remaining = std::collections::HashSet::new();
            let mut bloom = [0; BLOOM_BYTES];
            for lowered in [conversation_id.to_lowercase(), title.to_lowercase()] {
                bloom_add(&mut bloom, &lowered);
                insert_posting_grams(&lowered, &mut remaining);
            }
            let prefix = scope_prefix(conversation_id, &header.scope);
            self.visit_scope_metas(&mut snapshot, &prefix, |projection, transaction, meta| {
                if !retracted_pairs.contains(&(meta.ordinal, meta.turn_id.clone())) {
                    for (target, source) in bloom.iter_mut().zip(meta.bloom) {
                        *target |= source;
                    }
                    let text = projection.load_text(transaction, &meta)?;
                    insert_posting_grams(&text.to_lowercase(), &mut remaining);
                }
                Ok(())
            })?;
            vanished = removed_grams.difference(&remaining).copied().collect();
            vanished.sort_unstable();
            rebuilt_bloom = Some(bloom);
            let exclusion_key = key(
                &snapshot,
                GRAM_EXCLUSION_NAMESPACE,
                &scope_digest(conversation_id, &header.scope),
            )?;
            if remaining.len() <= GRAM_APPEND_OP_CAP
                && self
                    .database
                    .entity_get(&mut snapshot, &exclusion_key)?
                    .is_some()
            {
                let mut grams: Vec<[u8; 32]> = remaining.into_iter().collect();
                grams.sort_unstable();
                reinclude = Some(grams);
            }
        }
        drop(snapshot);

        let mut transaction = self.database.begin(tenant_id, owner_user_id)?;
        let (mut header, published) = self
            .current_scope(&mut transaction, conversation_id)?
            .ok_or_else(|| invalid_data("search scope disappeared during retraction"))?;
        if rebuild {
            // Every recorded item is in `items`: the scope is empty again
            // and counts as built at the newest explicit backfill.
            header.built_generation = read_rebuild_generation(&self.database, &mut transaction)?;
        }
        let was_incomplete = header.source_incomplete();
        let mut usage = read_usage(&self.database, &mut transaction)?;
        let mut retracted_bytes = 0u64;
        for row in doomed_rows {
            self.database.entity_delete(&mut transaction, row)?;
        }
        for state in &states {
            check_search_stop(&self.stop)?;
            let stored_key = item_key(&transaction, conversation_id, &header.scope, &state.item)?;
            self.database.entity_delete(&mut transaction, stored_key)?;
            for page in 0..encode_item(state)?.pages.len() {
                let page_key = item_entries_key(
                    &transaction,
                    conversation_id,
                    &header.scope,
                    &state.item,
                    page as u32,
                )?;
                self.database.entity_delete(&mut transaction, page_key)?;
            }
            header.chunk_count = header
                .chunk_count
                .checked_sub(state.documents())
                .ok_or_else(|| invalid_data("search chunk count underflow"))?;
            header.item_bytes = header
                .item_bytes
                .checked_sub(state.charged_bytes)
                .ok_or_else(|| invalid_data("search item usage underflow"))?;
            if state.oversized {
                header.incomplete_items = header
                    .incomplete_items
                    .checked_sub(1)
                    .ok_or_else(|| invalid_data("search coverage count underflow"))?;
            }
            usage = usage
                .checked_sub(state.charged_bytes)
                .ok_or_else(|| invalid_data("search projection usage underflow"))?;
            retracted_bytes += state.charged_bytes;
        }
        let mut gram_delta = 0i64;
        let digest = scope_digest(conversation_id, &header.scope);
        if let Some(bloom) = rebuilt_bloom {
            header.bloom = bloom;
            // Retraction always runs, even for a DEGRADED index: it alone
            // keeps stored rows and charged usage in lockstep. Only the
            // transaction write bound may leave charged leftovers behind.
            let scope_id =
                generation_dictionary::lookup(&self.database, &mut transaction, &digest)?
                    .ok_or_else(|| invalid_data("search scope dictionary assignment is missing"))?;
            for gram in vanished.iter().take(GRAM_REMOVE_OP_CAP) {
                check_search_stop(&self.stop)?;
                remove_gram_posting(
                    &self.database,
                    &mut transaction,
                    gram,
                    scope_id,
                    &mut gram_delta,
                )?;
            }
            if let Some(grams) = reinclude.filter(|_| {
                !matches!(
                    read_gram_state(&self.database, &mut transaction),
                    Ok(Some(GRAM_STATE_DEGRADED))
                )
            }) {
                let mut tripped = false;
                for gram in &grams {
                    check_search_stop(&self.stop)?;
                    add_gram_posting(
                        &self.database,
                        &mut transaction,
                        gram,
                        scope_id,
                        usage,
                        self.maximum_logical_bytes_per_owner,
                        &mut gram_delta,
                        &mut tripped,
                    )?;
                    if tripped {
                        break;
                    }
                }
                if tripped {
                    let stored_key = gram_state_key(&transaction)?;
                    self.database.entity_put(
                        &mut transaction,
                        stored_key,
                        vec![GRAM_STATE_DEGRADED],
                    )?;
                } else {
                    let exclusion_key = key(&transaction, GRAM_EXCLUSION_NAMESPACE, &digest)?;
                    gram_delta -= exclusion_key.key_bytes().len() as i64;
                    self.database
                        .entity_delete(&mut transaction, exclusion_key)?;
                }
            }
        }
        if retitle {
            let previous_charge = header_charge(&header)?;
            header.title = title.to_owned();
            usage = usage
                .checked_sub(previous_charge)
                .and_then(|n| n.checked_add(header_charge(&header).ok()?))
                .filter(|n| *n <= self.maximum_logical_bytes_per_owner)
                .ok_or_else(|| {
                    crate::resource_exhaustion::domain_bound(
                        "search title exceeds its resource budget",
                    )
                })?;
            let lowered = title.to_lowercase();
            bloom_add(&mut header.bloom, &lowered);
            let mut emission = self.scope_emission(&mut transaction, &digest)?;
            emit_text_grams(
                &self.database,
                &mut transaction,
                &lowered,
                &digest,
                usage,
                self.maximum_logical_bytes_per_owner,
                &mut gram_delta,
                &mut emission,
                &self.stop,
            )?;
            if emission.tripped {
                let stored_key = gram_state_key(&transaction)?;
                self.database.entity_put(
                    &mut transaction,
                    stored_key,
                    vec![GRAM_STATE_DEGRADED],
                )?;
            }
        }
        usage = usage
            .checked_add_signed(gram_delta)
            .filter(|n| *n <= self.maximum_logical_bytes_per_owner)
            .ok_or_else(|| {
                crate::resource_exhaustion::capacity_quota(
                    "search gram postings exceed their resource budget",
                )
            })?;
        if published {
            replace_partial(
                &self.database,
                &mut transaction,
                was_incomplete,
                header.source_incomplete(),
            )?;
        }
        self.store_scope_header(&mut transaction, &mut header, published)?;
        write_usage(&self.database, &mut transaction, usage)?;
        check_search_stop(&self.stop)?;
        self.database.commit(transaction)?;
        Ok(retracted_bytes)
    }

    /// Every meta row under `prefix` (within one scope), in key order.
    fn visit_scope_metas(
        &self,
        transaction: &mut AuthorityTransaction,
        prefix: &[u8],
        mut visit: impl FnMut(&Self, &mut AuthorityTransaction, TurnMeta) -> io::Result<()>,
    ) -> io::Result<()> {
        let (mut start, end) = EntityKey::prefix_range(
            transaction.tenant_id(),
            transaction.owner_user_id(),
            TURN_META_NAMESPACE,
            prefix,
        )?;
        loop {
            let rows =
                self.database
                    .entity_scan(transaction, &start, &end, GRAM_RETIRE_SCAN_BATCH)?;
            for (_, raw) in &rows {
                check_search_stop(&self.stop)?;
                visit(self, transaction, decode_meta(raw)?)?;
            }
            if rows.len() < GRAM_RETIRE_SCAN_BATCH {
                return Ok(());
            }
            let Some((last_key, _)) = rows.last() else {
                return Ok(());
            };
            let mut next = last_key.key_bytes().to_vec();
            next.push(0);
            start = key(transaction, TURN_META_NAMESPACE, &next)?;
        }
    }

    /// Make the conversation's scope current for `updated_at_ms`: publish an
    /// unpublished scope (staging an empty one, titled `title`, when the
    /// conversation has none), or move a published scope's ordered row to its
    /// new update time. A title change is applied before this call
    /// (`retract_scope_items`). Returns whether the scope became visible for
    /// the first time.
    pub(crate) fn publish_scope(
        &mut self,
        tenant_id: u64,
        owner_user_id: u64,
        conversation_id: &str,
        updated_at_ms: u64,
        title: &str,
    ) -> io::Result<bool> {
        validate_identity(
            conversation_id,
            "invalid search conversation ID",
            MAX_ID_BYTES,
        )?;
        let mut transaction = self.database.begin(tenant_id, owner_user_id)?;
        let initial_usage = read_usage(&self.database, &mut transaction)?;
        let mut usage = initial_usage;
        let mut gram_delta = 0i64;
        let (mut header, published, _, emission) = self.scope_for_write(
            &mut transaction,
            conversation_id,
            title,
            &mut usage,
            &mut gram_delta,
        )?;
        if header.title != title {
            return Err(invalid_input(
                "search scope title changes before it is published",
            ));
        }
        if published && header.updated_at_ms == updated_at_ms {
            return Ok(false);
        }
        if emission.tripped {
            let stored_key = gram_state_key(&transaction)?;
            self.database
                .entity_put(&mut transaction, stored_key, vec![GRAM_STATE_DEGRADED])?;
        }
        if published {
            let ordered = header_key(&transaction, header.updated_at_ms, conversation_id)?;
            self.database.entity_delete(&mut transaction, ordered)?;
        } else {
            let build = build_key(&transaction, conversation_id)?;
            self.database.entity_delete(&mut transaction, build)?;
            replace_partial(
                &self.database,
                &mut transaction,
                false,
                header.source_incomplete(),
            )?;
        }
        header.updated_at_ms = updated_at_ms;
        self.store_scope_header(&mut transaction, &mut header, true)?;
        usage = usage
            .checked_add_signed(gram_delta)
            .filter(|n| *n <= self.maximum_logical_bytes_per_owner)
            .ok_or_else(|| {
                crate::resource_exhaustion::capacity_quota(
                    "search gram postings exceed their resource budget",
                )
            })?;
        // A re-key of a published scope (every streaming event) changes no
        // charge: leave the usage row untouched.
        if usage != initial_usage {
            write_usage(&self.database, &mut transaction, usage)?;
        }
        check_search_stop(&self.stop)?;
        self.database.commit(transaction)?;
        Ok(!published)
    }

    pub fn remove_conversation(
        &mut self,
        tenant_id: u64,
        owner_user_id: u64,
        conversation_id: &str,
    ) -> io::Result<bool> {
        validate_identity(
            conversation_id,
            "invalid search conversation ID",
            MAX_ID_BYTES,
        )?;
        let mut transaction = self.database.begin(tenant_id, owner_user_id)?;
        let Some((header, published)) = self.current_scope(&mut transaction, conversation_id)?
        else {
            return Ok(false);
        };
        let mut usage = read_usage(&self.database, &mut transaction)?;
        if published {
            replace_partial(
                &self.database,
                &mut transaction,
                header.source_incomplete(),
                false,
            )?;
            let ordered = header_key(&transaction, header.updated_at_ms, conversation_id)?;
            self.database.entity_delete(&mut transaction, ordered)?;
            let active = active_key(&transaction, conversation_id)?;
            self.database.entity_delete(&mut transaction, active)?;
        } else {
            let build = build_key(&transaction, conversation_id)?;
            self.database.entity_delete(&mut transaction, build)?;
        }
        usage = usage
            .checked_sub(header_charge(&header)?)
            .and_then(|n| n.checked_sub(header.item_bytes))
            .ok_or_else(|| invalid_data("search projection usage underflow"))?;
        let mut gram_delta = 0i64;
        self.retire_scope_postings(&mut transaction, &header, &mut gram_delta)?;
        usage = usage
            .checked_add_signed(gram_delta)
            .ok_or_else(|| invalid_data("search gram posting usage underflow"))?;
        for namespace in [
            TURN_META_NAMESPACE,
            TURN_TEXT_NAMESPACE,
            ITEM_NAMESPACE,
            ITEM_ENTRIES_NAMESPACE,
        ] {
            let (start, end) =
                scope_range(&transaction, namespace, conversation_id, &header.scope)?;
            self.database
                .entity_retire_range(&mut transaction, &start, &end)?;
        }
        write_usage(&self.database, &mut transaction, usage)?;
        check_search_stop(&self.stop)?;
        self.database.commit(transaction)?;
        Ok(true)
    }

    /// Retract every gram posting of one scope: its exclusion marker (always,
    /// so markers never outlive their scope), its title/id postings and the
    /// per-document postings recomputed from each reassembled chunk text.
    /// Runs inside the same transaction that retires the scope's rows, so
    /// postings and content move atomically. A DEGRADED index keeps its
    /// frozen rows and their usage (the next versioned wipe reclaims both);
    /// the write bound may leave charged leftovers, which only ever become
    /// false candidates.
    fn retire_scope_postings(
        &self,
        transaction: &mut AuthorityTransaction,
        header: &Header,
        gram_delta: &mut i64,
    ) -> io::Result<()> {
        let conversation_id = header.conversation_id.as_str();
        let scope = header.scope.as_str();
        let digest = scope_digest(conversation_id, scope);
        let exclusion_key = key(transaction, GRAM_EXCLUSION_NAMESPACE, &digest)?;
        if self
            .database
            .entity_get(transaction, &exclusion_key)?
            .is_some()
        {
            *gram_delta -= exclusion_key.key_bytes().len() as i64;
            self.database.entity_delete(transaction, exclusion_key)?;
        }
        // Retraction always runs, even for a DEGRADED index: it alone keeps
        // stored rows and charged usage in lockstep (emission is what the
        // degraded state gates). Only the transaction write bound may leave
        // charged leftovers behind.
        let mut ops = 0usize;
        let mut seen = std::collections::HashSet::new();
        for lowered in [header.title.to_lowercase(), conversation_id.to_lowercase()] {
            retract_text_grams(
                &self.database,
                transaction,
                &lowered,
                &digest,
                gram_delta,
                &mut ops,
                &mut seen,
                &self.stop,
            )?;
        }
        let (mut start, end) =
            scope_range(transaction, TURN_META_NAMESPACE, conversation_id, scope)?;
        loop {
            let rows =
                self.database
                    .entity_scan(transaction, &start, &end, GRAM_RETIRE_SCAN_BATCH)?;
            let row_count = rows.len();
            for (_, raw) in &rows {
                check_search_stop(&self.stop)?;
                let meta = decode_meta(raw)?;
                if meta.conversation_id != conversation_id || meta.scope != scope {
                    return Err(invalid_data("search scope digest collision"));
                }
                // Text chunk loads spend point witnesses from the same
                // per-transaction budget as the retraction reads; charge them
                // so a gram-diverse mega scope stops with charged leftovers
                // instead of failing its removal.
                ops = ops.saturating_add(usize::from(meta.chunk_count));
                let text = self.load_text(transaction, &meta)?;
                retract_text_grams(
                    &self.database,
                    transaction,
                    &text.to_lowercase(),
                    &digest,
                    gram_delta,
                    &mut ops,
                    &mut seen,
                    &self.stop,
                )?;
            }
            if row_count < GRAM_RETIRE_SCAN_BATCH {
                *gram_delta -=
                    generation_dictionary::retire(&self.database, transaction, &digest)? as i64;
                return Ok(());
            }
            let Some((last_key, _)) = rows.last() else {
                *gram_delta -=
                    generation_dictionary::retire(&self.database, transaction, &digest)? as i64;
                return Ok(());
            };
            let mut next = last_key.key_bytes().to_vec();
            next.push(0);
            start = key(transaction, TURN_META_NAMESPACE, &next)?;
        }
    }

    fn load_text(
        &self,
        transaction: &mut AuthorityTransaction,
        meta: &TurnMeta,
    ) -> io::Result<String> {
        load_text_in_db(&self.database, transaction, meta)
    }
}

#[cfg(test)]
impl OpenTurnSearchProjection {
    /// Fixture: make the conversation's scope hold exactly `documents` (one
    /// Turn item per turn ID, in order, at revision 1) titled `title`, and
    /// publish it at `updated_at_ms`. Uses the worker's own write path.
    pub(crate) fn replace_conversation(
        &mut self,
        tenant_id: u64,
        owner_user_id: u64,
        conversation_id: &str,
        updated_at_ms: u64,
        title: &str,
        documents: &[TurnSearchDocument],
    ) -> io::Result<()> {
        self.stage_conversation(tenant_id, owner_user_id, conversation_id, title, documents)?;
        self.publish_scope(
            tenant_id,
            owner_user_id,
            conversation_id,
            updated_at_ms,
            title,
        )?;
        Ok(())
    }

    /// `replace_conversation` without the publish: a conversation indexed
    /// for the first time stays invisible.
    pub(crate) fn stage_conversation(
        &mut self,
        tenant_id: u64,
        owner_user_id: u64,
        conversation_id: &str,
        title: &str,
        documents: &[TurnSearchDocument],
    ) -> io::Result<()> {
        let source = std::collections::BTreeMap::new();
        let stale = self
            .diff_scope(tenant_id, owner_user_id, conversation_id, &source, &[])?
            .retract;
        self.retract_scope_items(
            tenant_id,
            owner_user_id,
            conversation_id,
            &stale,
            title,
            false,
        )?;
        let mut groups: Vec<(ScopeItemKey, Vec<&TurnSearchDocument>)> = Vec::new();
        for document in documents {
            match groups.last_mut() {
                Some((key, group)) if key.id == document.turn_id => group.push(document),
                _ => groups.push((ScopeItemKey::turn(&document.turn_id), vec![document])),
            }
        }
        let mut page: Vec<(usize, TurnSearchDocument, bool)> = Vec::new();
        for (index, (_, group)) in groups.iter().enumerate() {
            for (position, document) in group.iter().enumerate() {
                page.push((index, (*document).clone(), position + 1 == group.len()));
                if page.len() == SOURCE_PAGE_ROWS {
                    self.index_fixture_page(
                        tenant_id,
                        owner_user_id,
                        conversation_id,
                        title,
                        &groups,
                        &page,
                    )?;
                    page.clear();
                }
            }
        }
        if groups.is_empty() {
            // An empty conversation still has a scope: stage its header.
            let mut transaction = self.database.begin(tenant_id, owner_user_id)?;
            let mut usage = read_usage(&self.database, &mut transaction)?;
            let mut gram_delta = 0i64;
            let (mut header, published, _, _) = self.scope_for_write(
                &mut transaction,
                conversation_id,
                title,
                &mut usage,
                &mut gram_delta,
            )?;
            self.store_scope_header(&mut transaction, &mut header, published)?;
            write_usage(
                &self.database,
                &mut transaction,
                usage.checked_add_signed(gram_delta).unwrap(),
            )?;
            self.database.commit(transaction)?;
            return Ok(());
        }
        self.index_fixture_page(
            tenant_id,
            owner_user_id,
            conversation_id,
            title,
            &groups,
            &page,
        )
    }

    fn index_fixture_page(
        &mut self,
        tenant_id: u64,
        owner_user_id: u64,
        conversation_id: &str,
        title: &str,
        groups: &[(ScopeItemKey, Vec<&TurnSearchDocument>)],
        page: &[(usize, TurnSearchDocument, bool)],
    ) -> io::Result<()> {
        let mut runs: Vec<(usize, Vec<TurnSearchDocument>, bool)> = Vec::new();
        for (group, document, last) in page {
            match runs.last_mut() {
                Some((index, documents, run_last)) if index == group => {
                    documents.push(document.clone());
                    *run_last = *last;
                }
                _ => runs.push((*group, vec![document.clone()], *last)),
            }
        }
        let items: Vec<ScopeItem<'_>> = runs
            .iter()
            .map(|(group, documents, last)| ScopeItem {
                key: &groups[*group].0,
                revision: 1,
                content: ScopeItemContent::Documents {
                    documents,
                    last: *last,
                },
            })
            .collect();
        self.index_scope_items(tenant_id, owner_user_id, conversation_id, title, &items)
    }
}

#[cfg(test)]
mod tests;

// Public runtime owns capacity admission and retryable deferred opening.
pub(crate) use crate::turn_search_runtime::PublishedSearchView;
pub use crate::turn_search_runtime::TurnSearchProjection;

#[cfg(test)]
mod shutdown_checkpoint_tests {
    #[test]
    fn shutdown_checkpoint_retires_the_projection_wal_window() {
        let directory = tempfile::tempdir().unwrap();
        let mut projection =
            super::OpenTurnSearchProjection::initialize(directory.path(), 1 << 20).unwrap();
        // Empty window is an idempotent no-op, matching main authority stop retirement.
        assert_eq!(projection.checkpoint_wal_window_for_shutdown().unwrap(), 0);

        projection.set_owner_indexing(7, 11, true).unwrap();
        assert_eq!(projection.checkpoint_wal_window_for_shutdown().unwrap(), 0);

        // The retired window stays retired and is idempotent on repeat calls.
        assert_eq!(projection.checkpoint_wal_window_for_shutdown().unwrap(), 0);
        // Content survives its own retirement and reopen.
        assert!(projection.owner_indexing(7, 11).unwrap());
        drop(projection);
        let reopened = super::OpenTurnSearchProjection::open(directory.path(), 1 << 20).unwrap();
        assert!(reopened.owner_indexing(7, 11).unwrap());
    }
}
