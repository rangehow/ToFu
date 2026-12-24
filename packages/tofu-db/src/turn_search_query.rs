//! Bounded native search pages and owner/query/projection-bound continuations.
//! Reads only the disposable projection. A cursor holds keys and word bits,
//! never transcript text; generation changes restart the pending conversation.

use super::*;
use crate::generated_conversation_search::{
    CANDIDATE_SCAN_PAGE, CHUNK_SCAN_BATCH, CHUNK_SCAN_PAGE, CURSOR_BYTES, HEADER_SCAN_BATCH,
    MAX_PAGE_RESULTS, QUERY_CHARACTERS, QUERY_TERMS,
};
use base64::{engine::general_purpose::URL_SAFE, Engine as _};
use serde::{Deserialize, Serialize};
use std::collections::{HashSet, VecDeque};

#[cfg(test)]
thread_local! {
    static GENERATION_META_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

// Gram-posting candidate filter bounds: at most this many posting-list
// entries read per query and this many gram row lookups per candidate set;
// either exhaustion degrades the set to "unfiltered", never to an incomplete
// answer.
const GRAM_POSTING_READ_BUDGET: usize = 4_096;
const GRAM_SCANS_PER_SET: usize = 8;
const GRAM_ACTIVATE_AFTER_BARREN: usize = 2;

// Query-side gram digests mirror the emission widths: one width per term,
// chosen exactly like the bloom query path (plus width 1 for lone characters,
// which the bloom cannot filter but the posting index can).
fn posting_query_digests(value: &str) -> Vec<(u8, [u8; 32])> {
    let width = match value.chars().count() {
        0 => return Vec::new(),
        1 => 1,
        2 => 2,
        _ => 3,
    };
    let mut digests: Vec<(u8, [u8; 32])> = gram_ranges(value, width)
        .map(|(start, end)| {
            let gram = &value.as_bytes()[start..end];
            // Structural bytes (spaces, punctuation, underscores) discriminate
            // far better than alphanumerics in word-ish text; digits count as
            // ordinary content here, not as separators.
            let rareness = gram
                .iter()
                .filter(|byte| !byte.is_ascii_alphanumeric())
                .count() as u8;
            (rareness, gram_digest(gram))
        })
        .collect();
    // Rarest grams first: a discriminating gram shrinks the intersection in
    // one scan. Digest order ties keep the scan deterministic.
    digests.sort_unstable_by(|left, right| right.0.cmp(&left.0).then_with(|| left.1.cmp(&right.1)));
    digests.dedup_by_key(|(_, digest)| *digest);
    digests
}

/// In-place galloping sorted-slice intersection on strictly increasing `u64`
/// posting lists (zero allocation, zero hashing).
fn intersect_sorted_in_place(current: &mut Vec<u64>, other: &[u64]) {
    let mut write = 0usize;
    let mut i = 0usize;
    let mut j = 0usize;
    let cur_len = current.len();
    let oth_len = other.len();
    while i < cur_len && j < oth_len {
        let a = current[i];
        let b = other[j];
        if a == b {
            current[write] = a;
            write += 1;
            i += 1;
            j += 1;
        } else if a < b {
            i += 1;
            if i < cur_len && current[i] < b {
                let mut step = 1usize;
                let mut prev = i;
                while i < cur_len && current[i] < b {
                    prev = i;
                    let next = i.saturating_add(step);
                    if next >= cur_len {
                        i = cur_len;
                        break;
                    }
                    i = next;
                    step = step.saturating_mul(2);
                }
                let hi = i.min(cur_len);
                i = prev + 1 + current[prev + 1..hi].partition_point(|&x| x < b);
            }
        } else {
            j += 1;
            if j < oth_len && other[j] < a {
                let mut step = 1usize;
                let mut prev = j;
                while j < oth_len && other[j] < a {
                    prev = j;
                    let next = j.saturating_add(step);
                    if next >= oth_len {
                        j = oth_len;
                        break;
                    }
                    j = next;
                    step = step.saturating_mul(2);
                }
                let hi = j.min(oth_len);
                j = prev + 1 + other[prev + 1..hi].partition_point(|&x| x < a);
            }
        }
    }
    current.truncate(write);
}

/// Intersect the posting lists of every gram of every term. The result is a
/// sorted superset of the conversations any term can appear in (a conversation
/// whose title, id, or a chunk contains a term emitted every one of the term's
/// grams), or None when the read budget forces the caller back to the
/// unfiltered walk. Stable IDs resolve complete generation digests in an
/// owner-scoped dictionary. Exact verification rejects gram false candidates.
fn gram_candidate_set(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    terms: &[&str],
    budget: &mut usize,
    deadline_elapsed: &mut impl FnMut() -> bool,
) -> io::Result<Option<Vec<u64>>> {
    let mut digests = Vec::new();
    for term in terms {
        digests.extend(posting_query_digests(term));
    }
    digests.sort_unstable_by(|left, right| right.0.cmp(&left.0).then_with(|| left.1.cmp(&right.1)));
    digests.dedup_by_key(|(_, digest)| *digest);
    let mut set: Option<Vec<u64>> = None;
    for (_, digest) in digests.into_iter().take(GRAM_SCANS_PER_SET) {
        deadline(deadline_elapsed)?;
        let posting_key = key(transaction, GRAM_NAMESPACE, &digest)?;
        let Some(raw) = database.entity_get(transaction, &posting_key)? else {
            return Ok(Some(Vec::new()));
        };
        let entries = match decode_gram_list(&raw)? {
            GramList::Omni => continue,
            GramList::Entries(entries) => entries,
        };
        if *budget < entries.len() {
            return Ok(None);
        }
        *budget -= entries.len();
        match &mut set {
            None => set = Some(entries),
            Some(current) => intersect_sorted_in_place(current, &entries),
        }
        // Only an empty intersection short-circuits: the set is computed
        // lazily once a query has gone barren, so spending up to the scan
        // cap to discriminate it fully always beats walking on with a loose
        // candidate list.
        if set.as_ref().is_some_and(Vec::is_empty) {
            break;
        }
    }
    Ok(set)
}

#[derive(Debug, Serialize)]
pub struct ConversationSearchPage {
    pub items: Vec<ConversationSearchHit>,
    pub next_cursor: Option<String>,
    pub incomplete: bool,
}

pub(crate) struct ConversationSearchPageWithCoverage {
    pub page: ConversationSearchPage,
    pub source_incomplete: bool,
    pub owner_indexing_durable: bool,
}

fn cow_to_lowercase(value: &str) -> std::borrow::Cow<'_, str> {
    if value
        .bytes()
        .all(|byte| byte.is_ascii() && !byte.is_ascii_uppercase())
    {
        std::borrow::Cow::Borrowed(value)
    } else {
        std::borrow::Cow::Owned(value.to_lowercase())
    }
}

fn set_after(after: &mut Option<(u64, String)>, updated_at_ms: u64, conversation_id: &str) {
    match after {
        Some((ts, id)) => {
            *ts = updated_at_ms;
            id.clear();
            id.push_str(conversation_id);
        }
        None => *after = Some((updated_at_ms, conversation_id.to_owned())),
    }
}

fn finish_with_coverage(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    include_coverage: bool,
    page: ConversationSearchPage,
) -> io::Result<ConversationSearchPageWithCoverage> {
    if !include_coverage {
        return Ok(ConversationSearchPageWithCoverage {
            page,
            source_incomplete: false,
            owner_indexing_durable: false,
        });
    }
    let source_incomplete = partial_count(database, transaction)? > 0;
    let owner_indexing_durable = if source_incomplete || page.incomplete {
        false
    } else {
        owner_indexing_in_db(database, transaction)?
    };
    Ok(ConversationSearchPageWithCoverage {
        page,
        source_incomplete,
        owner_indexing_durable,
    })
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Continuation {
    version: u8,
    binding: String,
    phase: u8,
    after: Option<(u64, String)>,
    pending: Option<Pending>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Pending {
    generation: String,
    #[serde(with = "cursor_bytes")]
    after: Vec<u8>,
    mask: u32,
    phrase: bool,
    #[serde(with = "cursor_bytes")]
    best: Vec<u8>,
}

mod cursor_bytes {
    use super::*;
    pub fn serialize<S: serde::Serializer>(value: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&URL_SAFE.encode(value))
    }
    pub fn deserialize<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<u8>, D::Error> {
        let text = String::deserialize(deserializer)?;
        let bytes = URL_SAFE.decode(text).map_err(serde::de::Error::custom)?;
        if bytes.len() > MAX_ID_BYTES + 64 {
            return Err(serde::de::Error::custom("search key exceeds bound"));
        }
        Ok(bytes)
    }
}

#[cfg(test)]
fn record_generation_scans(&count: &usize) {
    GENERATION_META_SCANS.with(|current| current.set(current.get() + count));
}

fn deadline(check: &mut impl FnMut() -> bool) -> io::Result<()> {
    if check() {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "conversation search deadline elapsed",
        ));
    }
    Ok(())
}

fn normalize(request: &ConversationSearchRequest) -> io::Result<String> {
    if request.limit == 0
        || request.limit > MAX_PAGE_RESULTS
        || request.snippet_radius > 400
        || request.query.contains('\0')
        || request.query.chars().count() > QUERY_CHARACTERS
    {
        return Err(invalid_input("invalid conversation search bounds"));
    }
    let query = request.query.trim().to_lowercase();
    if query.chars().count() > QUERY_CHARACTERS || query.split_whitespace().count() > QUERY_TERMS {
        return Err(invalid_input("invalid conversation search query"));
    }
    Ok(query)
}

fn continuation(value: Option<&str>, binding: String, all_bits: u32) -> io::Result<Continuation> {
    let Some(value) = value.filter(|v| !v.is_empty()) else {
        return Ok(Continuation {
            version: 2,
            binding,
            ..Default::default()
        });
    };
    let bad = || crate::semantic_executor::validation_fence("invalid conversation search cursor");
    if value.len() > CURSOR_BYTES {
        return Err(bad());
    }
    let bytes = URL_SAFE.decode(value).map_err(|_| bad())?;
    let state: Continuation = serde_json::from_slice(&bytes).map_err(|_| bad())?;
    if state.version != 2
        || state.binding != binding
        || state.phase > 1
        || state
            .after
            .as_ref()
            .is_some_and(|(_, id)| id.is_empty() || id.len() > MAX_ID_BYTES || id.contains('\0'))
        || state.pending.as_ref().is_some_and(|p| {
            state.after.is_none()
                || p.generation.is_empty()
                || p.generation.len() > MAX_GENERATION_BYTES
                || p.after.len() > MAX_ID_BYTES + 64
                || p.best.len() > MAX_ID_BYTES + 64
                || p.mask & !all_bits != 0
        })
    {
        return Err(bad());
    }
    Ok(state)
}

fn page(
    items: Vec<ConversationSearchHit>,
    state: &Continuation,
    incomplete: bool,
) -> io::Result<ConversationSearchPage> {
    let bytes = serde_json::to_vec(state)
        .map_err(|_| invalid_data("search cursor serialization failed"))?;
    let cursor = URL_SAFE.encode(bytes);
    if cursor.len() > CURSOR_BYTES {
        return Err(crate::resource_exhaustion::domain_bound(
            "search cursor exceeds its budget",
        ));
    }
    Ok(ConversationSearchPage {
        items,
        next_cursor: Some(cursor),
        incomplete,
    })
}

fn rank(meta: &TurnMeta, phrase: bool) -> (bool, bool, bool, u64, &str, u32) {
    (
        !phrase,
        meta.role != "user",
        meta.match_field != "originalContent",
        meta.ordinal,
        meta.turn_id.as_str(),
        meta.chunk_index,
    )
}

pub(crate) fn search_page_with_coverage_in_database(
    database: &AuthorityDatabase,
    owner_admitted: bool,
    request: &ConversationSearchRequest,
    cursor: Option<&str>,
    include_coverage: bool,
    mut deadline_elapsed: impl FnMut() -> bool,
) -> io::Result<ConversationSearchPageWithCoverage> {
    let query = normalize(request)?;

    if !owner_admitted {
        return Ok(ConversationSearchPageWithCoverage {
            page: ConversationSearchPage {
                items: Vec::new(),
                next_cursor: None,
                incomplete: false,
            },
            source_incomplete: false,
            owner_indexing_durable: true,
        });
    }
    let mut words: Vec<&str> = Vec::new();
    for word in query.split_whitespace() {
        if !words.contains(&word) {
            words.push(word);
        }
    }
    let all_bits = u32::MAX.checked_shr(32 - words.len() as u32).unwrap_or(0);
    let word_blooms: Vec<_> = words.iter().map(|word| bloom_query_bits(word)).collect();
    // One snapshot per query: search, cursor binding, and page coverage all
    // read the exact same transaction snapshot (1 begin instead of 3).
    let mut transaction = database.begin(request.tenant_id, request.owner_user_id)?;
    let binding = digest(
        b"tofu-db:conversation-search:cursor:v2\0",
        &[
            database.authority_uuid().as_bytes(),
            &owner_binding_in_db(database, &mut transaction)?,
            &request.tenant_id.to_be_bytes(),
            &request.owner_user_id.to_be_bytes(),
            query.as_bytes(),
        ],
    );
    let mut state = continuation(cursor, URL_SAFE.encode(binding), all_bits)?;
    let mut items = Vec::new();
    if query.chars().count() < 2 {
        return finish_with_coverage(
            database,
            &mut transaction,
            include_coverage,
            ConversationSearchPage {
                items,
                next_cursor: None,
                incomplete: false,
            },
        );
    }
    // The posting index serves candidate sets only in its READY state;
    // every other state (legacy store, post-wipe backfill, budget-degraded)
    // takes the exact legacy full-walk path. Conversation generations
    // whose emission overflowed a write bound are always candidates.
    let mut gram_index_ready =
        read_gram_state(database, &mut transaction)? == Some(GRAM_STATE_READY);
    let mut gram_excluded: HashSet<u64> = HashSet::new();
    if gram_index_ready {
        let (start, end) = EntityKey::prefix_range(
            request.tenant_id,
            request.owner_user_id,
            GRAM_EXCLUSION_NAMESPACE,
            b"",
        )?;
        let rows = database.entity_scan(&mut transaction, &start, &end, GRAM_EXCLUSION_SCAN_CAP)?;
        if rows.len() == GRAM_EXCLUSION_SCAN_CAP {
            // Too many excluded generations to trust the index: walk.
            gram_index_ready = false;
        }
        for (stored_key, _) in &rows {
            let raw = stored_key.key_bytes();
            if raw.len() != 32 {
                return Err(invalid_data("search gram exclusion key is malformed"));
            }
            gram_excluded.insert(u64::from_be_bytes(
                raw[..8]
                    .try_into()
                    .map_err(|_| invalid_data("search gram exclusion key is malformed"))?,
            ));
        }
    }
    let mut all_word_blooms: Vec<usize> = word_blooms.iter().flatten().copied().collect();
    all_word_blooms.sort_unstable();
    all_word_blooms.dedup();
    let conversation_blooms = [bloom_query_bits(query.as_str()), all_word_blooms];
    let mut gram_sets: [Option<Option<Vec<u64>>>; 2] = [None, None];
    #[cfg(test)]
    let mut generation_meta_scans = 0_usize;
    let mut gram_budget = GRAM_POSTING_READ_BUDGET;
    let mut barren = 0usize;
    let mut headers_read = 0;
    let mut chunks_read = 0;
    let mut headers: VecDeque<(EntityKey, Vec<u8>)> = VecDeque::new();
    let mut headers_exhausted = false;
    while state.phase <= u8::from(words.len() > 1) {
        deadline(&mut deadline_elapsed)?;
        if headers_read >= CANDIDATE_SCAN_PAGE || chunks_read >= CHUNK_SCAN_PAGE {
            #[cfg(test)]
            record_generation_scans(&generation_meta_scans);
            let result_page = page(items, &state, true)?;
            return finish_with_coverage(database, &mut transaction, include_coverage, result_page);
        }
        let mut bloom_already_checked = false;
        let header = if state.pending.is_some() {
            chunks_read = 0;
            let (time, id) = state
                .after
                .as_ref()
                .ok_or_else(|| invalid_data("pending search cursor is missing after position"))?;
            let stored_key = header_key(&transaction, *time, id)?;
            let raw = database.entity_get(&mut transaction, &stored_key)?;
            match raw {
                Some(raw) => decode_header(&raw)?,
                None => {
                    let active_key = active_key(&transaction, id)?;
                    let raw = database.entity_get(&mut transaction, &active_key)?;
                    match raw {
                        Some(raw) => {
                            let header = decode_header(&raw)?;
                            state.pending = None;
                            state.after = None;
                            chunks_read = 0;
                            header
                        }
                        None => {
                            state.pending = None;
                            continue;
                        }
                    }
                }
            }
        } else if let Some((stored_key, raw)) = headers.pop_front() {
            let phase = usize::from(state.phase);
            let bloom_bits = gram_index_ready.then_some(conversation_blooms[phase].as_slice());
            match decode_header_with_bloom_precheck(stored_key.key_bytes(), &raw, bloom_bits)? {
                HeaderBloomPrecheck::Rejected {
                    updated_at_ms,
                    chunk_count,
                    conversation_id,
                } => {
                    headers_read += 1;
                    chunks_read = chunks_read
                        .saturating_add(usize::try_from(chunk_count).unwrap_or(usize::MAX));
                    state.pending = None;
                    set_after(&mut state.after, updated_at_ms, conversation_id);
                    barren += 1;
                    continue;
                }
                HeaderBloomPrecheck::Matched(header) => {
                    bloom_already_checked = bloom_bits.is_some();
                    header
                }
            }
        } else if headers_exhausted {
            state.phase += 1;
            state.after = None;
            headers_exhausted = false;
            barren = 0;
            continue;
        } else {
            let (mut start, end) = EntityKey::prefix_range(
                request.tenant_id,
                request.owner_user_id,
                HEADER_NAMESPACE,
                b"",
            )?;
            if let Some((time, id)) = &state.after {
                let mut next = header_key(&transaction, *time, id)?.key_bytes().to_vec();
                next.push(0);
                start = key(&transaction, HEADER_NAMESPACE, &next)?;
            }
            let batch = HEADER_SCAN_BATCH.min(CANDIDATE_SCAN_PAGE - headers_read);
            let rows = database.entity_scan(&mut transaction, &start, &end, batch)?;
            headers_exhausted = rows.len() < batch;
            headers.extend(rows);
            continue;
        };
        headers_read += 1;
        let binding = header.generation();
        if gram_index_ready
            && state
                .pending
                .as_ref()
                .is_none_or(|pending| pending.generation != binding)
        {
            let phase = usize::from(state.phase);
            if !bloom_already_checked
                && !bloom_might_contain(&header.bloom, &conversation_blooms[phase])
            {
                chunks_read = chunks_read
                    .saturating_add(usize::try_from(header.chunk_count).unwrap_or(usize::MAX));
                state.pending = None;
                set_after(
                    &mut state.after,
                    header.updated_at_ms,
                    &header.conversation_id,
                );
                barren += 1;
                continue;
            }
            if gram_sets[phase].is_none() && barren >= GRAM_ACTIVATE_AFTER_BARREN {
                let terms: &[&str] = if phase == 0 {
                    &[query.as_str()]
                } else {
                    &words
                };
                gram_sets[phase] = Some(gram_candidate_set(
                    database,
                    &mut transaction,
                    terms,
                    &mut gram_budget,
                    &mut deadline_elapsed,
                )?);
            }
            if let Some(candidates) = gram_sets[phase].as_ref().and_then(|set| set.as_ref()) {
                let skip = if candidates.is_empty() && gram_excluded.is_empty() {
                    true
                } else {
                    let digest = scope_digest(&header.conversation_id, &header.scope);
                    let fingerprint = u64::from_be_bytes(
                        digest[..8]
                            .try_into()
                            .map_err(|_| invalid_data("search scope digest is malformed"))?,
                    );
                    let scope_id =
                        generation_dictionary::lookup(database, &mut transaction, &digest)?
                            .ok_or_else(|| {
                                invalid_data("published search scope has no stable ID")
                            })?;
                    !gram_excluded.contains(&fingerprint)
                        && candidates.binary_search(&scope_id).is_err()
                };
                if skip {
                    chunks_read = chunks_read
                        .saturating_add(usize::try_from(header.chunk_count).unwrap_or(usize::MAX));
                    state.pending = None;
                    set_after(
                        &mut state.after,
                        header.updated_at_ms,
                        &header.conversation_id,
                    );
                    continue;
                }
            }
        }
        let title = cow_to_lowercase(&header.title);
        let title_hit = title.contains(&query);
        let id_hit = cow_to_lowercase(&header.conversation_id).contains(&query);
        let mut pending = state
            .pending
            .take()
            .filter(|p| p.generation == binding)
            .unwrap_or_else(|| Pending {
                generation: binding.clone(),
                mask: words.iter().enumerate().fold(0, |bits, (i, word)| {
                    bits | (u32::from(title.contains(word)) << i)
                }),
                ..Default::default()
            });
        set_after(
            &mut state.after,
            header.updated_at_ms,
            &header.conversation_id,
        );
        let mut best: Option<(TurnMeta, String, Option<String>, bool)> = None;
        if !pending.best.is_empty() {
            let (meta, text, lower, phrase) = cursor_chunk_in(
                database,
                &mut transaction,
                &header,
                &pending.best,
                &query,
                words[0],
            )?;
            best = Some((meta, text, lower, phrase));
        }
        let mut complete = title_hit || id_hit || !header.has_chunks();
        pending.phrase |= title_hit || id_hit;
        while !complete {
            deadline(&mut deadline_elapsed)?;
            let budget = CHUNK_SCAN_BATCH.min(CHUNK_SCAN_PAGE - chunks_read);
            if budget == 0 {
                state.pending = Some(pending);
                #[cfg(test)]
                record_generation_scans(&generation_meta_scans);
                let result_page = page(items, &state, true)?;
                return finish_with_coverage(
                    database,
                    &mut transaction,
                    include_coverage,
                    result_page,
                );
            }
            let (mut start, end) = scope_range(
                &transaction,
                TURN_META_NAMESPACE,
                &header.conversation_id,
                &header.scope,
            )?;
            if !pending.after.is_empty() {
                if !pending
                    .after
                    .starts_with(&scope_prefix(&header.conversation_id, &header.scope))
                {
                    return Err(invalid_input("search cursor escaped its scope"));
                }
                let mut next = pending.after.clone();
                next.push(0);
                start = key(&transaction, TURN_META_NAMESPACE, &next)?;
            }
            #[cfg(test)]
            {
                generation_meta_scans += 1;
            }
            let rows = database.entity_scan(&mut transaction, &start, &end, budget)?;
            chunks_read += rows.len();
            for (stored_key, raw) in &rows {
                deadline(&mut deadline_elapsed)?;
                if !meta_bloom_precheck(raw, &header.conversation_id, &header.scope, &word_blooms)?
                {
                    continue;
                }
                let meta = decode_meta(raw)?;
                let text = load_text_in_db(database, &mut transaction, &meta)?;
                let lowered_owned = if text
                    .bytes()
                    .all(|byte| byte.is_ascii() && !byte.is_ascii_uppercase())
                {
                    None
                } else {
                    Some(text.to_lowercase())
                };
                let lowered: &str = lowered_owned.as_deref().unwrap_or(&text);
                let phrase = lowered.contains(&query);
                pending.phrase |= phrase;
                let mut first_word = false;
                for (i, word) in words.iter().enumerate() {
                    let hit = if *word == query.as_str() {
                        phrase
                    } else {
                        lowered.contains(word)
                    };
                    if i == 0 {
                        first_word = hit;
                    }
                    pending.mask |= u32::from(hit) << i;
                }
                if (phrase || first_word)
                    && best.as_ref().is_none_or(|(old, _, _, old_phrase)| {
                        rank(&meta, phrase) < rank(old, *old_phrase)
                    })
                {
                    pending.best = stored_key.key_bytes().to_vec();
                    best = Some((meta, text, lowered_owned, phrase));
                }
            }
            if let Some((last_key, _)) = rows.last() {
                pending.after = last_key.key_bytes().to_vec();
            }
            complete = rows.len() < budget;
        }
        let matched = if state.phase == 0 {
            pending.phrase
        } else {
            !pending.phrase && pending.mask == all_bits
        };
        if matched {
            if title_hit || id_hit {
                pending.best.clear();
            }
            let (snippet, role, match_field, turn) = if title_hit {
                (String::new(), None, "title".to_owned(), None)
            } else if id_hit {
                (header.conversation_id.clone(), None, "id".to_owned(), None)
            } else if let Some((meta, text, lowered_owned, phrase)) = best {
                let lowered: &str = lowered_owned.as_deref().unwrap_or(&text);
                let term = if phrase { query.as_str() } else { words[0] };
                let turn = (!meta.turn_id.starts_with(ARCHIVED_SOURCE_PREFIX))
                    .then_some((meta.turn_id, meta.ordinal));
                (
                    make_snippet_with_lower(&text, lowered, term, request.snippet_radius),
                    Some(meta.role),
                    meta.match_field,
                    turn,
                )
            } else {
                (String::new(), None, "title".to_owned(), None)
            };
            let (turn_id, ordinal) = turn.unzip();
            items.push(ConversationSearchHit {
                id: header.conversation_id,
                snippet,
                role,
                match_field,
                turn_id,
                ordinal,
            });
        }
        if items.len() >= request.limit {
            #[cfg(test)]
            {
                record_generation_scans(&generation_meta_scans);
            }
            let result_page = page(items, &state, false)?;
            return finish_with_coverage(database, &mut transaction, include_coverage, result_page);
        }
        if matched {
            barren = 0;
        } else {
            barren += 1;
        }
    }
    #[cfg(test)]
    {
        record_generation_scans(&generation_meta_scans);
    }
    finish_with_coverage(
        database,
        &mut transaction,
        include_coverage,
        ConversationSearchPage {
            items,
            next_cursor: None,
            incomplete: false,
        },
    )
}

fn cursor_chunk_in(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    header: &Header,
    raw_key: &[u8],
    query: &str,
    first: &str,
) -> io::Result<(TurnMeta, String, Option<String>, bool)> {
    if !raw_key.starts_with(&scope_prefix(&header.conversation_id, &header.scope)) {
        return Err(invalid_input("search cursor escaped its scope"));
    }
    let stored_key = key(transaction, TURN_META_NAMESPACE, raw_key)?;
    let raw = database
        .entity_get(transaction, &stored_key)?
        .ok_or_else(|| invalid_input("search cursor chunk is unavailable"))?;
    let meta = decode_meta(&raw)?;
    let text = load_text_in_db(database, transaction, &meta)?;
    let lower_owned = if text
        .bytes()
        .all(|byte| byte.is_ascii() && !byte.is_ascii_uppercase())
    {
        None
    } else {
        Some(text.to_lowercase())
    };
    let lower: &str = lower_owned.as_deref().unwrap_or(&text);
    if meta.conversation_id != header.conversation_id
        || meta.scope != header.scope
        || !lower.contains(first)
    {
        return Err(invalid_input("search cursor chunk does not match"));
    }
    let phrase = lower.contains(query);
    Ok((meta, text, lower_owned, phrase))
}

impl OpenTurnSearchProjection {
    pub fn search(
        &self,
        request: &ConversationSearchRequest,
    ) -> io::Result<Vec<ConversationSearchHit>> {
        self.search_until(request, || false)
    }

    pub fn search_until(
        &self,
        request: &ConversationSearchRequest,
        deadline_elapsed: impl FnMut() -> bool,
    ) -> io::Result<Vec<ConversationSearchHit>> {
        Ok(self
            .search_page_until(request, None, deadline_elapsed)?
            .items)
    }

    pub fn search_page_until(
        &self,
        request: &ConversationSearchRequest,
        cursor: Option<&str>,
        deadline_elapsed: impl FnMut() -> bool,
    ) -> io::Result<ConversationSearchPage> {
        Ok(self
            .search_page_with_coverage_until(request, cursor, false, deadline_elapsed)?
            .page)
    }

    pub(crate) fn search_page_with_coverage_until(
        &self,
        request: &ConversationSearchRequest,
        cursor: Option<&str>,
        include_coverage: bool,
        deadline_elapsed: impl FnMut() -> bool,
    ) -> io::Result<ConversationSearchPageWithCoverage> {
        search_page_with_coverage_in_database(
            &self.database,
            self.owner_admitted(request.tenant_id, request.owner_user_id),
            request,
            cursor,
            include_coverage,
            deadline_elapsed,
        )
    }
}

#[cfg(test)]
fn make_snippet(text: &str, term: &str, radius: usize) -> String {
    if radius == 0 {
        return String::new();
    }
    let lower = text.to_lowercase();
    make_snippet_with_lower(text, &lower, term, radius)
}

fn make_snippet_with_lower(text: &str, lower: &str, term: &str, radius: usize) -> String {
    if radius == 0 {
        return String::new();
    }
    let Some(byte_position) = lower.find(term) else {
        return String::new();
    };
    if text.is_ascii() && lower.is_ascii() {
        let start = byte_position.saturating_sub(radius);
        let end = byte_position
            .saturating_add(term.len())
            .saturating_add(radius)
            .min(text.len());
        let slice = &text[start..end];
        if !slice.contains('\n') {
            return format!("…{}…", slice.trim());
        }
        return format!("…{}…", slice.replace('\n', " ").trim());
    }
    let position = lower[..byte_position].chars().count();
    let end_position = position + term.chars().count();
    let (mut start, mut end, mut offset) = (text.chars().count(), text.chars().count(), 0);
    for (index, character) in text.chars().enumerate() {
        let next = offset + character.to_lowercase().count();
        if offset <= position && position < next {
            start = index;
        }
        if offset < end_position && end_position <= next {
            end = index + 1;
            break;
        }
        offset = next;
    }
    let start = start.saturating_sub(radius);
    let snippet: String = text
        .chars()
        .skip(start)
        .take(end.saturating_add(radius) - start)
        .collect();
    format!("…{}…", snippet.replace('\n', " ").trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(query: &str) -> ConversationSearchRequest {
        ConversationSearchRequest {
            tenant_id: 7,
            owner_user_id: 11,
            query: query.into(),
            limit: 1,
            snippet_radius: 4,
        }
    }

    fn replace(
        projection: &mut OpenTurnSearchProjection,
        id: &str,
        time: u64,
        title: &str,
        rows: &[TurnSearchDocument],
    ) {
        projection
            .replace_conversation(7, 11, id, time, title, rows)
            .unwrap();
    }

    fn document(index: u32, text: &str) -> TurnSearchDocument {
        TurnSearchDocument {
            turn_id: "turn".into(),
            ordinal: 1,
            chunk_index: index,
            role: "user".into(),
            match_field: "content".into(),
            search_text: text.into(),
        }
    }

    fn collect_pages(
        projection: &OpenTurnSearchProjection,
        query: &str,
        limit: usize,
    ) -> Vec<(Vec<ConversationSearchHit>, Option<String>, bool)> {
        let mut request = request(query);
        request.limit = limit;
        let mut pages = Vec::new();
        let mut cursor = None;
        for _ in 0..64 {
            let page = projection
                .search_page_until(&request, cursor.as_deref(), || false)
                .unwrap();
            cursor = page.next_cursor.clone();
            pages.push((page.items, cursor.clone(), page.incomplete));
            if cursor.is_none() {
                break;
            }
        }
        pages
    }

    fn publish_gram_index(projection: &mut OpenTurnSearchProjection) {
        let mut transaction = projection.database.begin(7, 11).unwrap();
        let stored_key = gram_state_key(&transaction).unwrap();
        projection
            .database
            .entity_put(&mut transaction, stored_key, vec![GRAM_STATE_READY])
            .unwrap();
        projection.database.commit(transaction).unwrap();
    }

    #[test]
    fn conversation_bloom_preserves_title_and_id_recall() {
        let directory = tempfile::tempdir().unwrap();
        let mut projection =
            OpenTurnSearchProjection::initialize(directory.path(), 64 * 1024 * 1024).unwrap();
        replace(
            &mut projection,
            "id-needle-83742",
            200,
            "title-needle-91823",
            &[document(0, "unrelated body")],
        );
        let walk = collect_pages(&projection, "id-needle-83742", 2);
        assert_eq!(walk[0].0[0].id, "id-needle-83742");
        assert_eq!(walk[0].0[0].match_field, "id");
        let walk = collect_pages(&projection, "title-needle-91823", 2);
        assert_eq!(walk[0].0[0].id, "id-needle-83742");
        assert_eq!(walk[0].0[0].match_field, "title");
        let mut hit = request("title-needle-91823");
        hit.limit = 200;
        let hits = projection.search(&hit).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, "id-needle-83742");
        assert_eq!(hits[0].match_field, "title");
    }

    #[test]
    fn title_match_after_a_rebuild_does_not_reuse_the_old_body_cursor() {
        let directory = tempfile::tempdir().unwrap();
        let mut projection =
            OpenTurnSearchProjection::initialize(directory.path(), 64 * 1024 * 1024).unwrap();
        let rows = (0..=CHUNK_SCAN_PAGE)
            .map(|index| document(index as u32, "needle"))
            .collect::<Vec<_>>();
        replace(&mut projection, "conversation", 100, "unrelated", &rows);
        let mut request = request("needle absent");
        request.limit = 1;
        let first = projection
            .search_page_until(&request, None, || false)
            .unwrap();
        assert!(first.items.is_empty());
        let cursor = first.next_cursor.unwrap();
        replace(
            &mut projection,
            "conversation",
            200,
            "needle absent title",
            &rows,
        );
        let second = projection
            .search_page_until(&request, Some(&cursor), || false)
            .unwrap();
        assert_eq!(second.items[0].match_field, "title");
        assert_eq!(second.items[0].turn_id, None);
        assert_eq!(second.items[0].snippet, "");
    }

    #[test]
    fn body_match_after_a_rebuild_does_not_reuse_the_old_body_cursor() {
        let directory = tempfile::tempdir().unwrap();
        let mut projection =
            OpenTurnSearchProjection::initialize(directory.path(), 64 * 1024 * 1024).unwrap();
        let rows = (0..=CHUNK_SCAN_PAGE)
            .map(|index| document(index as u32, "needle"))
            .collect::<Vec<_>>();
        replace(&mut projection, "conversation", 100, "unrelated", &rows);
        let mut request = request("needle absent");
        request.limit = 1;
        let first = projection
            .search_page_until(&request, None, || false)
            .unwrap();
        assert!(first.items.is_empty());
        assert!(first.next_cursor.is_some());
        let rows = (0..=CHUNK_SCAN_PAGE)
            .map(|index| document(index as u32, "needle absent"))
            .collect::<Vec<_>>();
        replace(&mut projection, "conversation", 200, "unrelated", &rows);
        let hits = collect_pages(&projection, "needle absent", 1)
            .into_iter()
            .flat_map(|(items, _, _)| items)
            .collect::<Vec<_>>();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].match_field, "content");
        assert_eq!(hits[0].turn_id, Some("turn".into()));
    }

    #[test]
    #[ignore = "explicit real-data read comparison; set TOFU_SEARCH_FIXTURE"]
    fn real_source_projection_read_comparison() {
        let Some(fixture) = std::env::var_os("TOFU_SEARCH_FIXTURE") else {
            return;
        };
        let directory = std::env::var_os("TOFU_SEARCH_FIXTURE_OUTPUT")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| {
                std::env::temp_dir()
                    .join(format!("tofu-search-real-fixture-{}", std::process::id()))
            });
        let projection = if directory.join("CONTROL").exists() {
            OpenTurnSearchProjection::open(&directory, 4 * 1024 * 1024 * 1024).unwrap()
        } else {
            let mut projection =
                OpenTurnSearchProjection::initialize(&directory, 4 * 1024 * 1024 * 1024).unwrap();
            let source = std::fs::File::open(fixture).unwrap();
            let source = std::io::BufReader::new(source);
            for (index, line) in std::io::BufRead::lines(source).enumerate() {
                let line = line.unwrap();
                let conversation: serde_json::Value = serde_json::from_str(&line).unwrap();
                let id = conversation["id"].as_str().unwrap();
                let mut documents = Vec::new();
                for turn in conversation["turns"].as_array().unwrap() {
                    if turn["laneId"].as_str() != Some("main")
                        || matches!(turn["status"].as_str(), Some("pending" | "running"))
                    {
                        continue;
                    }
                    crate::search_text::chunks_for_turn(
                        turn["turnId"].as_str().unwrap(),
                        turn["ordinal"].as_u64().unwrap(),
                        turn["actor"].as_str().unwrap_or("assistant"),
                        turn["projection"].as_object().unwrap(),
                        &mut documents,
                    );
                }
                projection
                    .replace_conversation(
                        7,
                        11,
                        id,
                        conversation["updated_at"]
                            .as_u64()
                            .unwrap_or(index as u64 + 1),
                        conversation["title"].as_str().unwrap_or(""),
                        &documents,
                    )
                    .unwrap();
            }
            publish_gram_index(&mut projection);
            drop(projection);
            OpenTurnSearchProjection::open(&directory, 4 * 1024 * 1024 * 1024).unwrap()
        };
        for text in ["the", "json", "tofu", "nonexistent-search-token-198273"] {
            GENERATION_META_SCANS.with(|count| count.set(0));
            let mut request = request(text);
            request.limit = 20;
            let mut cursor = None;
            let started = std::time::Instant::now();
            let before =
                crate::fsync_stats::stage_calls(crate::fsync_stats::STAGE_ENTITY_PAGE_SOURCE_READ);
            let nanos =
                crate::fsync_stats::stage_nanos(crate::fsync_stats::STAGE_ENTITY_PAGE_SOURCE_READ);
            let mut hits = Vec::new();
            let mut pages = 0;
            loop {
                let page = projection
                    .search_page_until(&request, cursor.as_deref(), || false)
                    .unwrap();
                hits.extend(page.items);
                pages += 1;
                cursor = page.next_cursor;
                if cursor.is_none() {
                    break;
                }
            }
            eprintln!(
                "REAL_SEARCH query={text:?} elapsed_ms={} reads={} read_nanos={} hits={} pages={pages} generation_scans={}",
                started.elapsed().as_secs_f64() * 1000.0,
                crate::fsync_stats::stage_calls(crate::fsync_stats::STAGE_ENTITY_PAGE_SOURCE_READ) - before,
                crate::fsync_stats::stage_nanos(crate::fsync_stats::STAGE_ENTITY_PAGE_SOURCE_READ) - nanos,
                hits.len(),
                GENERATION_META_SCANS.with(std::cell::Cell::get),
            );
        }
    }

    #[test]
    #[ignore = "explicit real-data read comparison; set TOFU_SEARCH_BENCHMARK_DIR"]
    fn production_projection_read_comparison() {
        let Some(directory) = std::env::var_os("TOFU_SEARCH_BENCHMARK_DIR") else {
            return;
        };
        let projection = OpenTurnSearchProjection::open(
            std::path::Path::new(&directory),
            4 * 1024 * 1024 * 1024,
        )
        .unwrap();
        for text in ["the", "json", "tofu", "nonexistent-search-token-198273"] {
            GENERATION_META_SCANS.with(|count| count.set(0));
            let mut request = request(text);
            request.limit = 20;
            let mut cursor = None;
            let started = std::time::Instant::now();
            let before =
                crate::fsync_stats::stage_calls(crate::fsync_stats::STAGE_ENTITY_PAGE_SOURCE_READ);
            let nanos =
                crate::fsync_stats::stage_nanos(crate::fsync_stats::STAGE_ENTITY_PAGE_SOURCE_READ);
            let mut hits = Vec::new();
            let mut pages = 0;
            loop {
                let page = projection
                    .search_page_until(&request, cursor.as_deref(), || false)
                    .unwrap();
                hits.extend(page.items);
                pages += 1;
                cursor = page.next_cursor;
                if cursor.is_none() {
                    break;
                }
            }
            eprintln!(
                "PRODUCTION_SEARCH query={text:?} elapsed_ms={} reads={} read_nanos={} hits={} pages={pages} generation_scans={}",
                started.elapsed().as_secs_f64() * 1000.0,
                crate::fsync_stats::stage_calls(crate::fsync_stats::STAGE_ENTITY_PAGE_SOURCE_READ) - before,
                crate::fsync_stats::stage_nanos(crate::fsync_stats::STAGE_ENTITY_PAGE_SOURCE_READ) - nanos,
                hits.len(),
                GENERATION_META_SCANS.with(std::cell::Cell::get),
            );
        }
    }

    #[test]
    fn gram_index_matches_the_walk_byte_for_byte_across_a_query_battery() {
        let dir = tempfile::tempdir().unwrap();
        let mut projection =
            OpenTurnSearchProjection::initialize(dir.path(), 64 * 1024 * 1024).unwrap();
        replace(
            &mut projection,
            "alpha",
            500,
            "gamma alpha",
            &[document(0, "needle"), document(1, "other text")],
        );
        replace(
            &mut projection,
            "phrase",
            100,
            "",
            &[
                document(0, "alpha gamma phrase"),
                document(1, "second unrelated"),
            ],
        );
        replace(&mut projection, "title", 200, "alpha gamma", &[]);
        replace(
            &mut projection,
            "cross",
            300,
            "alpha",
            &[document(0, "gamma")],
        );
        replace(
            &mut projection,
            "unicode",
            400,
            "压缩包",
            &[document(0, "拖拽 压缩 test 界")],
        );
        replace(&mut projection, "empty", 600, "", &[]);
        replace(
            &mut projection,
            "roles",
            700,
            "",
            &[
                document(0, "assistant phrase"),
                document(1, "original phrase"),
            ],
        );
        let battery = [
            "alpha gamma",
            "needle",
            "压缩",
            "zz",
            "a b",
            "gamma alpha needle",
            "cross",
            "拖拽",
            "phrase",
            "roles",
            "界",
            "wqx",
            "te",
        ];
        let walk: Vec<_> = battery
            .iter()
            .map(|query| collect_pages(&projection, query, 2))
            .collect();
        publish_gram_index(&mut projection);
        for (query, expected) in battery.iter().zip(walk) {
            assert_eq!(
                &collect_pages(&projection, query, 2),
                &expected,
                "indexed pages diverge from the walk for {query:?}"
            );
        }
    }

    #[test]
    fn common_posting_gram_does_not_force_a_full_chunk_walk() {
        let directory = tempfile::tempdir().unwrap();
        let mut projection =
            OpenTurnSearchProjection::initialize(directory.path(), 64 * 1024 * 1024).unwrap();
        replace(
            &mut projection,
            "newest",
            200,
            "plain",
            &(0..4)
                .map(|index| document(index, "padding"))
                .collect::<Vec<_>>(),
        );
        replace(&mut projection, "match", 100, "plain", &[document(0, "to")]);
        for index in 0..5 {
            replace(
                &mut projection,
                &format!("older-{index}"),
                50 - index,
                "plain",
                &(0..4)
                    .map(|chunk| document(chunk, "unrelated"))
                    .collect::<Vec<_>>(),
            );
        }
        let legacy = collect_pages(&projection, "to", 20);
        publish_gram_index(&mut projection);
        GENERATION_META_SCANS.with(|count| count.set(0));
        let optimized = collect_pages(&projection, "to", 20);
        let optimized_scans = GENERATION_META_SCANS.with(std::cell::Cell::get);
        assert_eq!(optimized, legacy);
        assert_eq!(
            optimized_scans, 1,
            "only the matching generation needs its meta namespace scanned"
        );
    }

    #[test]
    fn gram_index_paginates_identically_past_the_header_page_budget() {
        let dir = tempfile::tempdir().unwrap();
        let mut projection =
            OpenTurnSearchProjection::initialize(dir.path(), 64 * 1024 * 1024).unwrap();
        for index in 0..(CANDIDATE_SCAN_PAGE + 44) {
            replace(
                &mut projection,
                &format!("conversation-{index:04}"),
                index as u64,
                if index % 3 == 0 {
                    "commonword title"
                } else {
                    "plain"
                },
                &[document(0, "commonword body")],
            );
        }
        for query in ["commonword", "commonword title", "wqabsent"] {
            for limit in [5, 200] {
                let walk = collect_pages(&projection, query, limit);
                publish_gram_index(&mut projection);
                assert_eq!(
                    collect_pages(&projection, query, limit),
                    walk,
                    "pagination diverges for {query:?} at limit {limit}"
                );
                // Restore the legacy walk for the next comparison.
                let mut transaction = projection.database.begin(7, 11).unwrap();
                let stored_key = gram_state_key(&transaction).unwrap();
                projection
                    .database
                    .entity_put(&mut transaction, stored_key, vec![GRAM_STATE_BUILDING])
                    .unwrap();
                projection.database.commit(transaction).unwrap();
            }
        }
    }

    #[test]
    fn gram_index_preserves_the_item_sequence_under_chunk_scan_pressure() {
        // Above the chunk scan page budget the legacy walk and the indexed
        // walk may cut pages at different boundaries (skipped conversations
        // charge no chunk reads), but the concatenated item sequence must
        // stay identical: the candidate filter only removes conversations
        // that cannot match.
        let dir = tempfile::tempdir().unwrap();
        let mut projection =
            OpenTurnSearchProjection::initialize(dir.path(), 64 * 1024 * 1024).unwrap();
        for index in 0..(CANDIDATE_SCAN_PAGE + 44) {
            let documents: Vec<TurnSearchDocument> = (0..3)
                .map(|chunk| {
                    if index % 97 == 0 && chunk == 1 {
                        document(chunk as u32, "needle here")
                    } else {
                        document(chunk as u32, "padding text")
                    }
                })
                .collect();
            replace(
                &mut projection,
                &format!("conversation-{index:04}"),
                index as u64,
                "plain",
                &documents,
            );
        }
        let mut request = request("needle");
        request.limit = 200;
        let collect_items = |projection: &OpenTurnSearchProjection| {
            let mut items = Vec::new();
            let mut cursor = None;
            for _ in 0..64 {
                let page = projection
                    .search_page_until(&request, cursor.as_deref(), || false)
                    .unwrap();
                items.extend(page.items);
                cursor = page.next_cursor;
                if cursor.is_none() {
                    break;
                }
            }
            items
        };
        let walk = collect_items(&projection);
        assert_eq!(walk.len(), 4);
        publish_gram_index(&mut projection);
        assert_eq!(collect_items(&projection), walk);
    }

    #[test]
    fn posting_query_digests_choose_the_emission_widths() {
        for (value, width) in [
            ("a", 1),
            ("ab", 2),
            ("abc", 3),
            ("abcd", 3),
            ("压缩", 2),
            ("压缩包", 3),
        ] {
            let digests = posting_query_digests(value);
            let expected: Vec<[u8; 32]> = gram_ranges(value, width)
                .map(|(start, end)| gram_digest(&value.as_bytes()[start..end]))
                .collect();
            let mut actual: Vec<[u8; 32]> = digests.into_iter().map(|(_, digest)| digest).collect();
            let mut expected = expected;
            actual.sort_unstable();
            expected.sort_unstable();
            assert_eq!(actual, expected, "digest widths diverge for {value:?}");
        }
        assert!(posting_query_digests("").is_empty());
    }

    #[test]
    fn empty_generation_keeps_title_terms_and_replacement_text_exact() {
        let dir = tempfile::tempdir().unwrap();
        let mut projection =
            OpenTurnSearchProjection::initialize(dir.path(), 64 * 1024 * 1024).unwrap();
        replace(&mut projection, "conversation", 1, "gamma alpha", &[]);
        let mut query = request("alpha gamma");
        let hits = projection.search(&query).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].match_field, "title");
        query.query = "needle".into();
        assert!(projection.search(&query).unwrap().is_empty());
        replace(
            &mut projection,
            "conversation",
            2,
            "gamma",
            &[document(0, "needle")],
        );
        assert_eq!(projection.search(&query).unwrap()[0].match_field, "content");
        replace(&mut projection, "conversation", 3, "alpha", &[]);
        assert!(projection.search(&query).unwrap().is_empty());
        query.query = "alpha".into();
        assert_eq!(projection.search(&query).unwrap()[0].match_field, "title");
    }

    #[test]
    fn batched_headers_preserve_empty_page_boundary_and_exhaustion() {
        let dir = tempfile::tempdir().unwrap();
        let mut projection =
            OpenTurnSearchProjection::initialize(dir.path(), 64 * 1024 * 1024).unwrap();
        for i in 0..CANDIDATE_SCAN_PAGE + HEADER_SCAN_BATCH + 1 {
            replace(
                &mut projection,
                &format!("conversation-{i:04}"),
                i as u64,
                if i < 2 { "needle" } else { "unrelated" },
                &[],
            );
        }
        let mut query = request("needle");
        query.limit = 2;
        let first = projection
            .search_page_until(&query, None, || false)
            .unwrap();
        assert!(first.items.is_empty() && first.incomplete);
        let second = projection
            .search_page_until(&query, first.next_cursor.as_deref(), || false)
            .unwrap();
        assert_eq!(
            second
                .items
                .iter()
                .map(|hit| hit.id.as_str())
                .collect::<Vec<_>>(),
            ["conversation-0001", "conversation-0000"]
        );
        let last = projection
            .search_page_until(&query, second.next_cursor.as_deref(), || false)
            .unwrap();
        assert!(last.items.is_empty() && last.next_cursor.is_none() && !last.incomplete);
    }

    #[test]
    fn query_bloom_preparation_preserves_all_unicode_substrings() {
        for text in [
            "a",
            "ab",
            "needle in a haystack",
            "压缩包拖拽",
            "İSTANBUL Straße",
        ] {
            let folded = text.to_lowercase();
            let mut bloom = [0; BLOOM_BYTES];
            bloom_add(&mut bloom, &folded);
            let characters: Vec<_> = folded.chars().collect();
            for start in 0..characters.len() {
                for end in start + 1..=characters.len() {
                    let term: String = characters[start..end].iter().collect();
                    assert!(
                        bloom_might_contain(&bloom, &bloom_query_bits(&term)),
                        "{term}"
                    );
                }
            }
        }
    }

    #[test]
    fn pages_preserve_phase_order_title_and_cross_chunk_terms_without_duplicates() {
        let dir = tempfile::tempdir().unwrap();
        let mut projection =
            OpenTurnSearchProjection::initialize(dir.path(), 64 * 1024 * 1024).unwrap();
        replace(
            &mut projection,
            "cross",
            500,
            "alpha",
            &[document(0, "gamma")],
        );
        replace(
            &mut projection,
            "phrase",
            100,
            "",
            &[document(0, "alpha gamma")],
        );
        replace(&mut projection, "title", 200, "alpha gamma", &[]);
        let request = request("alpha gamma");
        let mut cursor = None;
        let mut hits = Vec::new();
        for _ in 0..10 {
            let page = projection
                .search_page_until(&request, cursor.as_deref(), || false)
                .unwrap();
            hits.extend(page.items);
            cursor = page.next_cursor;
            if cursor.is_none() {
                break;
            }
        }
        assert!(cursor.is_none());
        assert_eq!(
            hits.iter().map(|h| h.id.as_str()).collect::<Vec<_>>(),
            ["title", "phrase", "cross"]
        );
        assert_eq!(hits[0].match_field, "title");
        assert_eq!(hits[0].role, None);
        assert_eq!(hits[1].role.as_deref(), Some("user"));
        assert_eq!(hits[2].match_field, "title");
    }

    #[test]
    fn huge_conversation_continues_inside_chunks_and_restarts_changed_generation() {
        let dir = tempfile::tempdir().unwrap();
        let mut projection =
            OpenTurnSearchProjection::initialize(dir.path(), 64 * 1024 * 1024).unwrap();
        let mut documents: Vec<_> = (0..600)
            .map(|i| {
                let mut row = document(i, &format!("alpha{}", "界".repeat(4091)));
                row.turn_id = "t".repeat(MAX_ID_BYTES);
                row
            })
            .collect();
        documents[0].search_text = "alpha".into();
        documents[599].search_text = "gamma".into();
        replace(&mut projection, "long", 200, "", &documents);
        let mut request = request("alpha gamma");
        let first = projection
            .search_page_until(&request, None, || false)
            .unwrap();
        assert!(first.incomplete && first.items.is_empty());
        let cursor = first.next_cursor.unwrap();
        assert!(cursor.len() <= CURSOR_BYTES);
        for (owner, query) in [(12, "alpha gamma"), (11, "other")] {
            request.owner_user_id = owner;
            request.query = query.into();
            assert_eq!(
                projection
                    .search_page_until(&request, Some(&cursor), || false)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidInput
            );
        }
        request.owner_user_id = 11;
        request.query = "alpha gamma".into();
        let mut cursor = Some(cursor);
        let mut hits = Vec::new();
        for _ in 0..10 {
            let page = projection
                .search_page_until(&request, cursor.as_deref(), || false)
                .unwrap();
            hits.extend(page.items);
            cursor = page.next_cursor;
            if cursor.is_none() {
                break;
            }
        }
        assert!(cursor.is_none());
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].snippet, "…alpha…");
        let first = projection
            .search_page_until(&request, None, || false)
            .unwrap();
        replace(&mut projection, "long", 200, "", &[document(0, "gamma")]);
        let page = projection
            .search_page_until(&request, first.next_cursor.as_deref(), || false)
            .unwrap();
        assert!(page.items.is_empty() && page.next_cursor.is_none());
    }

    #[test]
    fn hits_address_the_matching_live_turn_but_never_archived_text() {
        let dir = tempfile::tempdir().unwrap();
        let mut projection =
            OpenTurnSearchProjection::initialize(dir.path(), 64 * 1024 * 1024).unwrap();
        let mut live = vec![document(0, "intro"), document(0, "the needle reply")];
        live[0].turn_id = "turn-a".into();
        live[1].turn_id = "turn-b".into();
        live[1].ordinal = 7;
        replace(&mut projection, "live", 300, "", &live);
        let mut archived = document(0, "an archived needle");
        archived.turn_id = format!("{ARCHIVED_SOURCE_PREFIX}[\"archive\",3]");
        replace(&mut projection, "archived", 200, "", &[archived]);
        replace(
            &mut projection,
            "titled",
            100,
            "needle title",
            &[document(0, "needle")],
        );
        let mut request = request("needle");
        request.limit = 10;
        let hits = projection.search(&request).unwrap();
        let turns: Vec<_> = hits
            .iter()
            .map(|hit| (hit.id.as_str(), hit.turn_id.as_deref(), hit.ordinal))
            .collect();
        assert_eq!(
            turns,
            [
                ("live", Some("turn-b"), Some(7)),
                ("archived", None, None),
                ("titled", None, None),
            ]
        );
        assert!(hits[1].snippet.contains("needle"));
        let encoded = serde_json::to_value(&hits[0]).unwrap();
        assert_eq!(encoded["turn_id"], "turn-b");
        assert_eq!(encoded["ordinal"], 7);
        assert!(serde_json::to_value(&hits[2]).unwrap()["turn_id"].is_null());
    }

    #[test]
    fn snippet_unicode_expansion_and_source_preference_match_contract() {
        assert_eq!(make_snippet("CAFÉ xxxxxxxxxxxxx", "café", 4), "…CAFÉ xxx…");
        assert_eq!(
            make_snippet("İabc NEEDLE tail", "needle", 2),
            "…c NEEDLE t…"
        );
        let dir = tempfile::tempdir().unwrap();
        let mut projection =
            OpenTurnSearchProjection::initialize(dir.path(), 64 * 1024 * 1024).unwrap();
        let mut documents = vec![
            document(0, "assistant phrase"),
            document(1, "original phrase"),
        ];
        documents[0].role = "assistant".into();
        documents[1].match_field = "originalContent".into();
        replace(&mut projection, "c", 1, "", &documents);
        let hit = projection.search(&request("phrase")).unwrap().remove(0);
        assert_eq!(hit.match_field, "originalContent");
        assert_eq!(hit.role.as_deref(), Some("user"));
        assert_eq!(
            (hit.turn_id.as_deref(), hit.ordinal),
            (Some("turn"), Some(1))
        );
        for query in [
            "x\0y".to_owned(),
            "a".repeat(513),
            vec!["word"; 33].join(" "),
        ] {
            assert_eq!(
                projection.search(&request(&query)).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
    }

    #[test]
    #[ignore = "Wave P3 release benchmark"]
    fn bench_p3_gram_posting_write_and_query() {
        use crate::vfs::{DeterministicVfs, Vfs};
        use std::sync::Arc;
        use std::time::Instant;

        let vfs = Arc::new(DeterministicVfs::new(None));
        vfs.create_dir(std::path::Path::new("/search")).unwrap();
        vfs.sync_directory(std::path::Path::new("/")).unwrap();
        let mut projection = OpenTurnSearchProjection::initialize_with_vfs(
            std::path::Path::new("/search"),
            vfs,
            256 * 1024 * 1024,
        )
        .unwrap();
        projection
            .prepare_owner(7, 11, uuid::Uuid::new_v4(), None)
            .unwrap();

        let started_write = Instant::now();
        for c in 0..60usize {
            let conv_id = format!("conv-bench-{c:04}");
            let title = format!("Architecture discussion topic {c} storage engine");
            let mut docs = Vec::new();
            for t in 0..4usize {
                let text = format!(
                    "Conversation {c} turn {t}: optimizing database recovery witness, concurrent clock caches, zstd chunk decoding, gram posting intersection, and recency directory backfill for cluster_{} shard_{}.",
                    c % 7,
                    t % 3
                );
                docs.push(TurnSearchDocument {
                    turn_id: format!("turn-{t:02}"),
                    ordinal: t as u64,
                    search_text: text,
                    chunk_index: 0,
                    role: if t % 2 == 0 { "user" } else { "assistant" }.to_owned(),
                    match_field: "content".to_owned(),
                });
            }
            replace(
                &mut projection,
                &conv_id,
                1_700_000_000_000 + c as u64,
                &title,
                &docs,
            );
        }
        let write_ms = started_write.elapsed().as_secs_f64() * 1_000.0;
        projection.mark_gram_index_ready(7, 11).unwrap();

        // Benchmark gram_candidate_set directly (500 multi-word queries)
        let queries: [&[&str]; 4] = [
            &["concurrent", "clock", "caches", "cluster_3"],
            &["recovery", "witness", "zstd", "cluster_5"],
            &["gram", "posting", "intersection", "shard_2"],
            &["recency", "directory", "backfill", "cluster_1"],
        ];
        let mut tx = projection.database.begin(7, 11).unwrap();
        let started_cand = Instant::now();
        let mut total_hits = 0usize;
        for i in 0..500usize {
            let mut budget = GRAM_POSTING_READ_BUDGET;
            let res = gram_candidate_set(
                &projection.database,
                &mut tx,
                queries[i % queries.len()],
                &mut budget,
                &mut || false,
            )
            .unwrap()
            .unwrap();
            total_hits += res.len();
        }
        drop(tx);
        let cand_ms = started_cand.elapsed().as_secs_f64() * 1_000.0;

        // Benchmark full end-to-end multi-word search (200 queries)
        let full_queries = [
            "concurrent clock cluster_3",
            "recovery witness cluster_5",
            "gram posting shard_2",
            "recency backfill cluster_1",
        ];
        let started_search = Instant::now();
        let mut search_hits = 0usize;
        for i in 0..200usize {
            let mut req = request(full_queries[i % full_queries.len()]);
            req.limit = 10;
            let hits = projection.search(&req).unwrap();
            search_hits += hits.len();
        }
        let search_ms = started_search.elapsed().as_secs_f64() * 1_000.0;
        println!(
            "P3_BENCH_GRAM_SEARCH write_60c_ms={write_ms:.3} gram_cand_500_ms={cand_ms:.3} cand_hits={total_hits} full_search_200_ms={search_ms:.3} search_hits={search_hits}"
        );
    }
}
