//! Tenant-global observability log aggregates with a bounded sweep index.
//!
//! Fingerprint UTF-8 bytes are physical document keys and the sweep index is
//! (big-endian last_seen, fingerprint), so sweep candidate order matches the
//! legacy SQLite (last_seen, fingerprint) index exactly. A retained insertion
//! sequence preserves legacy rowid tie order for every query sort.

use std::io;

use serde_json::{json, Value};

use crate::authority::{AuthorityDatabase, AuthorityTransaction};
use crate::entity::EntityKey;
use crate::generated_tofudb_ir::{
    LOG_AGGREGATE_DOCUMENT_NAMESPACE, LOG_AGGREGATE_SEQUENCE_NAMESPACE,
    LOG_AGGREGATE_SWEEP_INDEX_NAMESPACE, MAX_LEGACY_DOCUMENT_BYTES,
    MAX_LOG_AGGREGATE_DOCUMENT_BYTES, MAX_LOG_AGGREGATE_FINGERPRINT_CHARACTERS,
    MAX_LOG_AGGREGATE_FLUSH_BATCH, MAX_LOG_AGGREGATE_LEVEL_CHARACTERS,
    MAX_LOG_AGGREGATE_LOGGER_CHARACTERS, MAX_LOG_AGGREGATE_QUERY_ROWS, MAX_LOG_AGGREGATE_ROW_COUNT,
    MAX_LOG_AGGREGATE_SAMPLE_CHARACTERS, MAX_LOG_AGGREGATE_SCAN_ROWS,
    MAX_LOG_AGGREGATE_SWEEP_BATCH, MAX_LOG_AGGREGATE_TEMPLATE_CHARACTERS,
};
use crate::versioned_document::{self, PutRequest};

const LOGICAL_NAMESPACE: &str = "log_aggregates";
const SEQUENCE_KEY: &[u8] = b"next";

fn invalid_input(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn invalid_data(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
pub struct FlushRow {
    pub fingerprint: String,
    pub level: String,
    pub logger: String,
    pub template: String,
    pub sample: String,
    pub count: u64,
    pub first_seen: u64,
    pub last_seen: u64,
}

impl FlushRow {
    pub(crate) fn valid(&self) -> bool {
        !self.fingerprint.is_empty()
            && self.fingerprint.chars().count() <= MAX_LOG_AGGREGATE_FINGERPRINT_CHARACTERS
            && !self.level.is_empty()
            && self.level.chars().count() <= MAX_LOG_AGGREGATE_LEVEL_CHARACTERS
            && self.logger.chars().count() <= MAX_LOG_AGGREGATE_LOGGER_CHARACTERS
            && self.template.chars().count() <= MAX_LOG_AGGREGATE_TEMPLATE_CHARACTERS
            && self.sample.chars().count() <= MAX_LOG_AGGREGATE_SAMPLE_CHARACTERS
            && (1..=MAX_LOG_AGGREGATE_ROW_COUNT).contains(&self.count)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum QuerySort {
    Count,
    LastSeen,
    Level,
}

fn document_key(transaction: &AuthorityTransaction, fingerprint: &str) -> io::Result<EntityKey> {
    EntityKey::new(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        LOG_AGGREGATE_DOCUMENT_NAMESPACE,
        fingerprint.as_bytes(),
    )
}

fn sweep_index_key(
    transaction: &AuthorityTransaction,
    last_seen: u64,
    fingerprint: &str,
) -> io::Result<EntityKey> {
    let mut key_bytes = Vec::with_capacity(8 + fingerprint.len());
    key_bytes.extend_from_slice(&last_seen.to_be_bytes());
    key_bytes.extend_from_slice(fingerprint.as_bytes());
    EntityKey::new(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        LOG_AGGREGATE_SWEEP_INDEX_NAMESPACE,
        &key_bytes,
    )
}

fn sweep_index_range(transaction: &AuthorityTransaction) -> io::Result<(EntityKey, EntityKey)> {
    EntityKey::prefix_range(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        LOG_AGGREGATE_SWEEP_INDEX_NAMESPACE,
        b"",
    )
}

fn sequence_key(transaction: &AuthorityTransaction) -> io::Result<EntityKey> {
    EntityKey::new(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        LOG_AGGREGATE_SEQUENCE_NAMESPACE,
        SEQUENCE_KEY,
    )
}

fn read_sequence(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
) -> io::Result<u64> {
    match database.entity_get(transaction, &sequence_key(transaction)?)? {
        None => Ok(0),
        Some(raw) => {
            let bytes: [u8; 8] = raw
                .try_into()
                .map_err(|_| invalid_data("log-aggregate sequence is malformed"))?;
            Ok(u64::from_le_bytes(bytes))
        }
    }
}

fn write_sequence(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    next: u64,
) -> io::Result<()> {
    database.entity_put(
        transaction,
        sequence_key(transaction)?,
        next.to_le_bytes().to_vec(),
    )
}

struct AggregateDocument {
    fingerprint: String,
    level: String,
    logger: String,
    template: String,
    sample: String,
    count: u64,
    first_seen: u64,
    last_seen: u64,
    sequence: u64,
}

fn decode_document(raw: &[u8], expected_fingerprint: &str) -> io::Result<AggregateDocument> {
    let document: Value = serde_json::from_slice(raw)
        .map_err(|_| invalid_data("log-aggregate document is malformed"))?;
    let object = document
        .as_object()
        .ok_or_else(|| invalid_data("log-aggregate document is not an object"))?;
    let text = |field: &str| object.get(field).and_then(Value::as_str);
    let number = |field: &str| object.get(field).and_then(Value::as_u64);
    let fingerprint = text("fingerprint");
    if fingerprint != Some(expected_fingerprint) {
        return Err(invalid_data(
            "log-aggregate fingerprint does not match its key",
        ));
    }
    let (level, logger, template, sample) = match (
        text("level"),
        text("logger"),
        text("template"),
        text("sample"),
    ) {
        (Some(level), Some(logger), Some(template), Some(sample)) => {
            (level, logger, template, sample)
        }
        _ => return Err(invalid_data("log-aggregate text fields are malformed")),
    };
    let (count, first_seen, last_seen, sequence) = match (
        number("count"),
        number("first_seen"),
        number("last_seen"),
        number("seq"),
    ) {
        (Some(count), Some(first_seen), Some(last_seen), Some(sequence))
            if (1..=MAX_LOG_AGGREGATE_ROW_COUNT).contains(&count) =>
        {
            (count, first_seen, last_seen, sequence)
        }
        _ => return Err(invalid_data("log-aggregate counters are malformed")),
    };
    Ok(AggregateDocument {
        fingerprint: expected_fingerprint.to_owned(),
        level: level.to_owned(),
        logger: logger.to_owned(),
        template: template.to_owned(),
        sample: sample.to_owned(),
        count,
        first_seen,
        last_seen,
        sequence,
    })
}

fn encode_document(document: &AggregateDocument) -> io::Result<Vec<u8>> {
    let value_json = serde_json::to_vec(&json!({
        "fingerprint": document.fingerprint,
        "level": document.level,
        "logger": document.logger,
        "template": document.template,
        "sample": document.sample,
        "count": document.count,
        "first_seen": document.first_seen,
        "last_seen": document.last_seen,
        "seq": document.sequence,
    }))
    .map_err(|_| invalid_input("log-aggregate document cannot be encoded"))?;
    if value_json.len() > MAX_LOG_AGGREGATE_DOCUMENT_BYTES {
        return Err(crate::resource_exhaustion::domain_bound(
            "log-aggregate document exceeds its bound",
        ));
    }
    Ok(value_json)
}

fn get_document(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    fingerprint: &str,
) -> io::Result<Option<AggregateDocument>> {
    let key = document_key(transaction, fingerprint)?;
    versioned_document::get_value_with_blob_owner_bounded(
        database,
        transaction,
        &key,
        LOGICAL_NAMESPACE,
        fingerprint,
        transaction.owner_user_id(),
        MAX_LOG_AGGREGATE_DOCUMENT_BYTES,
    )?
    .map(|raw| decode_document(&raw, fingerprint))
    .transpose()
}

fn put_document(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    document: &AggregateDocument,
    now_ms: u64,
) -> io::Result<()> {
    versioned_document::put_with_blob_owner_bounded(
        database,
        transaction,
        PutRequest {
            key: document_key(transaction, &document.fingerprint)?,
            namespace: LOGICAL_NAMESPACE.to_owned(),
            logical_key: document.fingerprint.clone(),
            value_json: encode_document(document)?,
            expected_version: None,
            updated_at_ms: now_ms,
        },
        transaction.owner_user_id(),
        MAX_LOG_AGGREGATE_DOCUMENT_BYTES,
    )
    .map(|_| ())
}

pub(crate) fn flush(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    rows: &[FlushRow],
    cutoff_ms: Option<u64>,
    now_ms: u64,
) -> io::Result<Vec<u8>> {
    if rows.len() > MAX_LOG_AGGREGATE_FLUSH_BATCH || rows.iter().any(|row| !row.valid()) {
        return Err(invalid_input("invalid log-aggregate flush batch"));
    }
    for row in rows {
        let merged = match get_document(database, transaction, &row.fingerprint)? {
            Some(existing) => {
                database.entity_delete(
                    transaction,
                    sweep_index_key(transaction, existing.last_seen, &row.fingerprint)?,
                )?;
                AggregateDocument {
                    count: existing
                        .count
                        .checked_add(row.count)
                        .filter(|count| *count <= MAX_LOG_AGGREGATE_ROW_COUNT)
                        .ok_or_else(|| {
                            crate::resource_exhaustion::domain_bound(
                                "log-aggregate counter exceeds its bound",
                            )
                        })?,
                    last_seen: row.last_seen,
                    sample: row.sample.clone(),
                    ..existing
                }
            }
            None => {
                let next = read_sequence(database, transaction)?
                    .checked_add(1)
                    .ok_or_else(|| {
                        crate::resource_exhaustion::accounting_overflow(
                            "log-aggregate sequence overflow",
                        )
                    })?;
                write_sequence(database, transaction, next)?;
                AggregateDocument {
                    fingerprint: row.fingerprint.clone(),
                    level: row.level.clone(),
                    logger: row.logger.clone(),
                    template: row.template.clone(),
                    sample: row.sample.clone(),
                    count: row.count,
                    first_seen: row.first_seen,
                    last_seen: row.last_seen,
                    sequence: next - 1,
                }
            }
        };
        database.entity_put(
            transaction,
            sweep_index_key(transaction, merged.last_seen, &merged.fingerprint)?,
            vec![1],
        )?;
        put_document(database, transaction, &merged, now_ms)?;
    }
    let mut swept = 0_u64;
    if let Some(cutoff) = cutoff_ms {
        let (start, end) = sweep_index_range(transaction)?;
        let candidates =
            database.entity_scan(transaction, &start, &end, MAX_LOG_AGGREGATE_SWEEP_BATCH)?;
        for (index_key, _) in candidates {
            let key_bytes = index_key.key_bytes();
            if key_bytes.len() < 9 {
                return Err(invalid_data("log-aggregate sweep index key is malformed"));
            }
            let last_seen_bytes: [u8; 8] = key_bytes[..8]
                .try_into()
                .map_err(|_| invalid_data("log-aggregate sweep index key is malformed"))?;
            let last_seen = u64::from_be_bytes(last_seen_bytes);
            if last_seen >= cutoff {
                break;
            }
            let fingerprint = std::str::from_utf8(&key_bytes[8..])
                .map_err(|_| invalid_data("log-aggregate sweep index key is malformed"))?;
            if get_document(database, transaction, fingerprint)?.is_none() {
                return Err(invalid_data("log-aggregate sweep index is inconsistent"));
            }
            database.entity_delete(transaction, document_key(transaction, fingerprint)?)?;
            database.entity_delete(transaction, index_key)?;
            swept += 1;
        }
    }
    serde_json::to_vec(&json!({"flushed": rows.len(), "swept": swept}))
        .map_err(|_| invalid_data("log-aggregate flush response cannot be encoded"))
}

fn simple_folded_contains(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    let folded: Vec<u32> = haystack
        .chars()
        .map(|character| crate::generated_unicode_simple_fold::simple_case_fold(character as u32))
        .collect();
    let needle: Vec<u32> = needle
        .chars()
        .map(|character| crate::generated_unicode_simple_fold::simple_case_fold(character as u32))
        .collect();
    needle.len() <= folded.len()
        && folded
            .windows(needle.len())
            .any(|window| window == needle.as_slice())
}

pub(crate) fn query(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    level: &str,
    q: &str,
    sort: QuerySort,
    limit: usize,
) -> io::Result<Vec<u8>> {
    if level.chars().count() > MAX_LOG_AGGREGATE_LEVEL_CHARACTERS
        || q.chars().count() > MAX_LOG_AGGREGATE_TEMPLATE_CHARACTERS
        || !(1..=MAX_LOG_AGGREGATE_QUERY_ROWS).contains(&limit)
    {
        return Err(invalid_input("invalid log-aggregate query"));
    }
    let (start, mut page_end) = sweep_index_range(transaction)?;
    let mut matches = Vec::new();
    let mut scanned = 0_usize;
    // Scan newest-first via the `(last_seen_be, fingerprint)` sweep index and
    // stop cleanly at `MAX_LOG_AGGREGATE_SCAN_ROWS` so accumulating >4096 rows
    // never permanently bricks `log_aggregate.query` with
    // `database_resource_exhausted`.
    while scanned < MAX_LOG_AGGREGATE_SCAN_ROWS {
        let page_size = (MAX_LOG_AGGREGATE_SCAN_ROWS - scanned)
            .min(crate::generated_tofudb_ir::MAX_ENTITY_RANGE_ROWS);
        let page = database.entity_scan_reverse(transaction, &start, &page_end, page_size)?;
        if page.is_empty() {
            break;
        }
        let fetched = page.len();
        for (index_key, _) in &page {
            let key_bytes = index_key.key_bytes();
            if key_bytes.len() < 9 {
                return Err(invalid_data("log-aggregate sweep index key is malformed"));
            }
            let fingerprint = std::str::from_utf8(&key_bytes[8..])
                .map_err(|_| invalid_data("log-aggregate sweep index key is malformed"))?;
            let document = get_document(database, transaction, fingerprint)?
                .ok_or_else(|| invalid_data("log-aggregate document disappeared"))?;
            scanned += 1;
            if (!level.is_empty() && document.level != level)
                || !simple_folded_contains(&document.template, q)
            {
                continue;
            }
            matches.push(document);
        }
        if fetched < page_size || scanned >= MAX_LOG_AGGREGATE_SCAN_ROWS {
            break;
        }
        let Some((last_key, _)) = page.last() else {
            break;
        };
        page_end = last_key.clone();
    }
    let total_rows = matches.len() as u64;
    let total_events = matches.iter().fold(0_u64, |total, document| {
        total.saturating_add(document.count)
    });
    match sort {
        QuerySort::Count => matches.sort_by(|left, right| {
            right
                .count
                .cmp(&left.count)
                .then(right.last_seen.cmp(&left.last_seen))
                .then(left.sequence.cmp(&right.sequence))
        }),
        QuerySort::LastSeen => matches.sort_by(|left, right| {
            right
                .last_seen
                .cmp(&left.last_seen)
                .then(left.sequence.cmp(&right.sequence))
        }),
        QuerySort::Level => matches.sort_by(|left, right| {
            left.level
                .cmp(&right.level)
                .then(right.count.cmp(&left.count))
                .then(left.sequence.cmp(&right.sequence))
        }),
    }
    let mut items = Vec::with_capacity(matches.len().min(limit));
    let mut response_bytes = 64_usize;
    for document in matches.iter().take(limit) {
        let item = json!({
            "fingerprint": document.fingerprint,
            "level": document.level,
            "logger": document.logger,
            "template": document.template,
            "sample": document.sample,
            "count": document.count,
            "first_seen": document.first_seen,
            "last_seen": document.last_seen,
        });
        response_bytes = response_bytes
            .checked_add(
                serde_json::to_vec(&item)
                    .map_err(|_| invalid_data("log-aggregate response cannot be encoded"))?
                    .len()
                    + 1,
            )
            .filter(|bytes| *bytes <= MAX_LEGACY_DOCUMENT_BYTES)
            .ok_or_else(|| {
                crate::resource_exhaustion::domain_bound("log-aggregate response exceeds 8 MiB")
            })?;
        items.push(item);
    }
    serde_json::to_vec(&json!({
        "items": items,
        "total_rows": total_rows,
        "total_events": total_events,
    }))
    .map_err(|_| invalid_data("log-aggregate query response cannot be encoded"))
}

#[cfg(test)]
mod tests {
    use super::{simple_folded_contains, QuerySort};

    #[test]
    fn simple_folded_contains_matches_sqlite_icu_like_semantics() {
        assert_eq!(
            crate::generated_unicode_simple_fold::ICU_UNICODE_VERSION,
            (17, 0, 0)
        );
        assert_eq!(
            crate::generated_unicode_simple_fold::SIMPLE_CASE_FOLDING_COUNT,
            1512
        );
        assert!(simple_folded_contains("anything", ""));
        assert!(simple_folded_contains("Error: Disk FULL", "disk full"));
        assert!(simple_folded_contains("Error: Disk FULL", "DISK"));
        assert!(!simple_folded_contains("Error", "disk"));
        assert!(!simple_folded_contains("ab", "abc"));
        // ICU folds per code point with Unicode simple case folding.
        assert!(simple_folded_contains("caf\u{e9}", "CAF\u{c9}"));
        assert!(simple_folded_contains("\u{3b1}", "\u{391}")); // alpha
        assert!(simple_folded_contains("\u{3c2}", "\u{3a3}")); // final sigma ~ SIGMA
        assert!(simple_folded_contains("\u{212a}", "k")); // Kelvin sign
        assert!(simple_folded_contains("\u{1e9e}", "\u{df}")); // simple-only sharp-s map
        assert!(simple_folded_contains("\u{1f88}", "\u{1f80}")); // simple Greek map
        assert!(!simple_folded_contains("\u{df}", "ss")); // sharp s: no full fold
        assert!(!simple_folded_contains("\u{fb00}", "ff")); // ligature: no full fold
        assert!(!simple_folded_contains("\u{130}", "i")); // dotted capital I
    }

    #[test]
    fn query_sort_variants_cover_the_legacy_orders() {
        use super::{flush, query, AuthorityDatabase, FlushRow};
        use serde_json::Value;

        let directory = tempfile::tempdir().unwrap();
        let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
        let rows = vec![
            // sequence 0: ERROR, count=10, last_seen=300
            FlushRow {
                fingerprint: "fp-err-early".to_owned(),
                level: "ERROR".to_owned(),
                logger: "storage".to_owned(),
                template: "Disk FULL on volume".to_owned(),
                sample: "Disk FULL on /data".to_owned(),
                count: 10,
                first_seen: 100,
                last_seen: 300,
            },
            // sequence 1: ERROR, tied count=10, tied last_seen=300 (must sort after seq 0)
            FlushRow {
                fingerprint: "fp-err-tie".to_owned(),
                level: "ERROR".to_owned(),
                logger: "storage".to_owned(),
                template: "Disk full on wal".to_owned(),
                sample: "Disk full on wal-1".to_owned(),
                count: 10,
                first_seen: 110,
                last_seen: 300,
            },
            // sequence 2: WARNING, tied count=10, newer last_seen=500 (must beat seq 0/1 in Count & LastSeen)
            FlushRow {
                fingerprint: "fp-warn-new".to_owned(),
                level: "WARNING".to_owned(),
                logger: "net".to_owned(),
                template: "Slow peer response".to_owned(),
                sample: "Slow peer response 12s".to_owned(),
                count: 10,
                first_seen: 200,
                last_seen: 500,
            },
            // sequence 3: CRITICAL, highest count=25, oldest last_seen=150
            FlushRow {
                fingerprint: "fp-crit-top".to_owned(),
                level: "CRITICAL".to_owned(),
                logger: "kernel".to_owned(),
                template: "Corruption detected".to_owned(),
                sample: "Corruption detected #1".to_owned(),
                count: 25,
                first_seen: 50,
                last_seen: 150,
            },
            // sequence 4: ERROR, lower count=3, newest last_seen=700
            FlushRow {
                fingerprint: "fp-err-latest".to_owned(),
                level: "ERROR".to_owned(),
                logger: "auth".to_owned(),
                template: "Token expired".to_owned(),
                sample: "Token expired for user".to_owned(),
                count: 3,
                first_seen: 650,
                last_seen: 700,
            },
        ];

        let mut tx = database.begin(7, 11).unwrap();
        let flushed: Value =
            serde_json::from_slice(&flush(&database, &mut tx, &rows, None, 1_000).unwrap())
                .unwrap();
        database.commit(tx).unwrap();
        assert_eq!(flushed["flushed"], 5);
        assert_eq!(flushed["swept"], 0);

        let run_query = |level: &str, q: &str, sort: QuerySort, limit: usize| -> Value {
            let mut tx = database.begin(7, 11).unwrap();
            let raw = query(&database, &mut tx, level, q, sort, limit).unwrap();
            serde_json::from_slice(&raw).unwrap()
        };
        let fingerprints = |response: &Value| -> Vec<String> {
            response["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|item| item["fingerprint"].as_str().unwrap().to_owned())
                .collect()
        };

        // Count: count DESC, last_seen DESC, sequence ASC.
        let by_count = run_query("", "", QuerySort::Count, 10);
        assert_eq!(by_count["total_rows"], 5);
        assert_eq!(by_count["total_events"], 58);
        assert_eq!(
            fingerprints(&by_count),
            vec![
                "fp-crit-top",
                "fp-warn-new",
                "fp-err-early",
                "fp-err-tie",
                "fp-err-latest",
            ]
        );

        // LastSeen: last_seen DESC, sequence ASC.
        let by_last_seen = run_query("", "", QuerySort::LastSeen, 10);
        assert_eq!(
            fingerprints(&by_last_seen),
            vec![
                "fp-err-latest",
                "fp-warn-new",
                "fp-err-early",
                "fp-err-tie",
                "fp-crit-top",
            ]
        );

        // Level: level ASC ("CRITICAL" < "ERROR" < "WARNING"), count DESC, sequence ASC.
        let by_level = run_query("", "", QuerySort::Level, 10);
        assert_eq!(
            fingerprints(&by_level),
            vec![
                "fp-crit-top",
                "fp-err-early",
                "fp-err-tie",
                "fp-err-latest",
                "fp-warn-new",
            ]
        );

        // Filtering by level and case-folded template, plus limit preserving totals.
        let filtered = run_query("ERROR", "disk full", QuerySort::Count, 1);
        assert_eq!(filtered["total_rows"], 2);
        assert_eq!(filtered["total_events"], 20);
        assert_eq!(fingerprints(&filtered), vec!["fp-err-early"]);
    }

    #[test]
    fn query_stays_bounded_newest_first_when_rows_exceed_scan_limit() {
        use super::{
            flush, query, AuthorityDatabase, FlushRow, MAX_LOG_AGGREGATE_FLUSH_BATCH,
            MAX_LOG_AGGREGATE_SCAN_ROWS,
        };
        use serde_json::Value;

        let directory = tempfile::tempdir().unwrap();
        let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
        let overflow_count = 64_usize;
        let total = MAX_LOG_AGGREGATE_SCAN_ROWS + overflow_count;

        let mut inserted = 0_usize;
        while inserted < total {
            let batch_end = (inserted + MAX_LOG_AGGREGATE_FLUSH_BATCH).min(total);
            let rows: Vec<FlushRow> = (inserted..batch_end)
                .map(|i| FlushRow {
                    fingerprint: format!("fp-{i:05}"),
                    level: if i % 2 == 0 {
                        "ERROR".to_owned()
                    } else {
                        "WARNING".to_owned()
                    },
                    logger: "runtime".to_owned(),
                    template: format!("event template {i}"),
                    sample: format!("event sample {i}"),
                    count: 1,
                    first_seen: 1_000 + i as u64,
                    last_seen: 1_000 + i as u64,
                })
                .collect();
            let mut tx = database.begin(7, 11).unwrap();
            flush(&database, &mut tx, &rows, None, 100_000).unwrap();
            database.commit(tx).unwrap();
            inserted = batch_end;
        }

        let mut tx = database.begin(7, 11).unwrap();
        let raw = query(&database, &mut tx, "", "", QuerySort::LastSeen, 5)
            .expect("log_aggregate.query must not brick when >4096 rows exist");
        let parsed: Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(parsed["total_rows"], MAX_LOG_AGGREGATE_SCAN_ROWS as u64);
        assert_eq!(parsed["total_events"], MAX_LOG_AGGREGATE_SCAN_ROWS as u64);
        let items = parsed["items"].as_array().unwrap();
        assert_eq!(items.len(), 5);
        // Must surface the newest rows (highest last_seen) first.
        assert_eq!(items[0]["fingerprint"], format!("fp-{:05}", total - 1));
        assert_eq!(items[4]["fingerprint"], format!("fp-{:05}", total - 5));

        // Filtering over the bounded newest window still works cleanly.
        let mut tx = database.begin(7, 11).unwrap();
        let raw_filtered = query(
            &database,
            &mut tx,
            "ERROR",
            "template",
            QuerySort::Count,
            10,
        )
        .expect("filtered query must also succeed above scan bound");
        let filtered: Value = serde_json::from_slice(&raw_filtered).unwrap();
        assert_eq!(
            filtered["total_rows"],
            (MAX_LOG_AGGREGATE_SCAN_ROWS / 2) as u64
        );
    }
}
