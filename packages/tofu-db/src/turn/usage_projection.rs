//! Per-Turn usage rows of one conversation's main lane
//! (`conversation.turn_usage`, docs/STORAGE.md "Per-Turn usage projection").
//!
//! Entry point: main_lane. The compact activity index carries every main-lane
//! Turn's time (its projection `timestamp` read tolerantly, else its creation
//! time: the time `conversation.activity_dates` counts), so only Turns inside
//! the requested window are materialized, one at a time, and each is dropped
//! after its usage-bearing projection fields are copied. Authorities created
//! before that index read each legacy Turn once, like the activity fallback.
//! The response grows with priced Turns, never with transcript bytes; the
//! stored `usage` and `apiRounds` are only read.
use super::*;
use serde::de::{DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};

/// Projection fields that attribute a Turn's usage to a model and provider.
const USAGE_ATTRIBUTION_FIELDS: [&str; 5] =
    ["model", "preset", "effort", "provider_id", "providerId"];

/// Receipt fields retained per `apiRounds` entry by `usage_row`.
const API_ROUND_RECEIPT_FIELDS: [&str; 13] = [
    "usageReceiptId",
    "taskId",
    "sourceRound",
    "round",
    "model",
    "provider_id",
    "providerId",
    "accountId",
    "subscriptionProvider",
    "requestTimestampMs",
    "pricingEvidence",
    "usage",
    "cost",
];

/// Selective usage-only Turn extract decoded directly from validated JSON bytes
/// without constructing `serde_json::Value` trees for multi-MB `segments`,
/// `toolRounds`, `thinking`, `timingTrace`, or `content` bodies.
struct UsageTurnExtract {
    created_at: u64,
    has_projection_head: bool,
    projection: Option<Map<String, Value>>,
}

struct UsageTurnSeed {
    include_content_chars: usize,
}

impl<'de> DeserializeSeed<'de> for UsageTurnSeed {
    type Value = UsageTurnExtract;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for UsageTurnSeed {
    type Value = UsageTurnExtract;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("a Turn document object")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut created_at: u64 = 0;
        let mut has_projection_head = false;
        let mut projection: Option<Map<String, Value>> = None;
        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "createdAt" => {
                    let val = map.next_value::<Value>()?;
                    created_at = val.as_u64().unwrap_or(0);
                }
                "_projectionHead" => {
                    let val = map.next_value::<Value>()?;
                    if !val.is_null() {
                        has_projection_head = true;
                    }
                }
                "projection" => {
                    projection = map.next_value_seed(UsageProjectionOptionSeed {
                        include_content_chars: self.include_content_chars,
                    })?;
                }
                _ => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(UsageTurnExtract {
            created_at,
            has_projection_head,
            projection,
        })
    }
}

struct UsageProjectionOptionSeed {
    include_content_chars: usize,
}

impl<'de> DeserializeSeed<'de> for UsageProjectionOptionSeed {
    type Value = Option<Map<String, Value>>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for UsageProjectionOptionSeed {
    type Value = Option<Map<String, Value>>;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("a Turn projection object")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut proj = Map::new();
        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "timestamp" | "usage" | "model" | "preset" | "effort" | "provider_id"
                | "providerId" => {
                    proj.insert(key, map.next_value::<Value>()?);
                }
                "apiRounds" => {
                    let rounds = map.next_value_seed(UsageApiRoundsSeed)?;
                    if let Some(arr) = rounds {
                        proj.insert("apiRounds".to_owned(), Value::Array(arr));
                    }
                }
                "content" if self.include_content_chars > 0 => {
                    let val = map.next_value::<Value>()?;
                    if let Some(s) = val.as_str() {
                        let clipped: String = s.chars().take(self.include_content_chars).collect();
                        proj.insert("content".to_owned(), Value::String(clipped));
                    }
                }
                _ => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(Some(proj))
    }

    fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_str<E: serde::de::Error>(self, _: &str) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(None)
    }
}

struct UsageApiRoundsSeed;

impl<'de> DeserializeSeed<'de> for UsageApiRoundsSeed {
    type Value = Option<Vec<Value>>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for UsageApiRoundsSeed {
    type Value = Option<Vec<Value>>;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("an apiRounds array")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut rounds = Vec::new();
        while let Some(item) = seq.next_element_seed(UsageApiRoundItemSeed)? {
            rounds.push(item);
        }
        Ok(Some(rounds))
    }

    fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_str<E: serde::de::Error>(self, _: &str) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
        Ok(None)
    }
}

struct UsageApiRoundItemSeed;

impl<'de> DeserializeSeed<'de> for UsageApiRoundItemSeed {
    type Value = Value;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for UsageApiRoundItemSeed {
    type Value = Value;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("an apiRounds element")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut obj = Map::new();
        while let Some(key) = map.next_key::<String>()? {
            if API_ROUND_RECEIPT_FIELDS.contains(&key.as_str()) {
                obj.insert(key, map.next_value::<Value>()?);
            } else {
                map.next_value::<IgnoredAny>()?;
            }
        }
        Ok(Value::Object(obj))
    }

    fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
        Ok(Value::Null)
    }

    fn visit_bool<E: serde::de::Error>(self, v: bool) -> Result<Self::Value, E> {
        Ok(Value::Bool(v))
    }

    fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Self::Value, E> {
        Ok(Value::from(v))
    }

    fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Self::Value, E> {
        Ok(Value::from(v))
    }

    fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<Self::Value, E> {
        Ok(Value::from(v))
    }

    fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
        Ok(Value::String(v.to_owned()))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(Value::Array(Vec::new()))
    }
}

/// Extract ONLY usage-relevant fields from a stored Turn document.
///
/// For settled Turns (no `_projectionHead`), parses raw bytes with a selective
/// `IgnoredAny` visitor so multi-MB `segments`, `toolRounds`, `thinking`,
/// `timingTrace`, and `content` bodies are skipped without allocating `Value`
/// DOM trees. Live Turns with `_projectionHead` fall back to `materialize_turn`
/// to reconstruct their active projection head cleanly.
fn read_turn_usage_extract(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    stored: &[u8],
    include_content_chars: usize,
) -> io::Result<(u64, Map<String, Value>)> {
    let (_, bytes) = crate::versioned_document::materialize_stored_document_bounded(
        database,
        transaction.tenant_id(),
        transaction.owner_user_id(),
        stored,
        DOCUMENT_IDENTITY,
        crate::generated_tofudb_ir::MAX_TURN_SNAPSHOT_BYTES,
    )?;
    let mut de = serde_json::Deserializer::from_slice(&bytes);
    let extract = UsageTurnSeed {
        include_content_chars,
    }
    .deserialize(&mut de)
    .map_err(|_| invalid_data("turn document is malformed"))?;
    de.end()
        .map_err(|_| invalid_data("turn document is malformed"))?;
    if !extract.has_projection_head {
        let projection = extract
            .projection
            .ok_or_else(|| invalid_data("turn projection is malformed"))?;
        return Ok((extract.created_at, projection));
    }
    // Live unsettled Turn with a `_projectionHead` patch chain: materialize full head.
    let mut turn = materialize_turn(database, transaction, stored)?;
    let created_at = turn.get("createdAt").and_then(Value::as_u64).unwrap_or(0);
    let projection = turn
        .remove("projection")
        .and_then(|v| match v {
            Value::Object(map) => Some(map),
            _ => None,
        })
        .ok_or_else(|| invalid_data("turn projection is malformed"))?;
    Ok((created_at, projection))
}

pub(crate) struct MainLaneUsage {
    pub message_count: u64,
    pub rows: Vec<Value>,
    pub title_fallback: String,
}

pub(crate) fn in_window(time: i128, window: (i64, i64)) -> bool {
    i128::from(window.0) <= time && time < i128::from(window.1)
}

/// First `characters` Unicode scalar values of a string `content`, else "".
pub(crate) fn content_prefix(message: &Map<String, Value>, characters: usize) -> String {
    message
        .get("content")
        .and_then(Value::as_str)
        .map(|content| content.chars().take(characters).collect())
        .unwrap_or_default()
}

/// One usage row from a public message or Turn projection, or None when it
/// carries no non-empty usage object.
pub(crate) fn usage_row(
    message: &Map<String, Value>,
    index: u64,
    timestamp: Option<Value>,
) -> Option<Value> {
    let usage = message
        .get("usage")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let has_usage = !usage.is_empty();
    let mut row = Map::new();
    row.insert("index".to_owned(), Value::from(index));
    row.insert("usage".to_owned(), Value::Object(usage));
    if let Some(timestamp) = timestamp {
        row.insert("timestamp".to_owned(), timestamp);
    }
    for field in USAGE_ATTRIBUTION_FIELDS {
        if let Some(value) = message.get(field) {
            row.insert(field.to_owned(), value.clone());
        }
    }
    if let Some(rounds) = message.get("apiRounds").and_then(Value::as_array) {
        if rounds.iter().any(|item| {
            item.get("usage").is_some_and(Value::is_object)
                || item.get("cost").is_some_and(Value::is_object)
                || item
                    .get("usageReceiptId")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty())
                || (item
                    .get("taskId")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty())
                    && item
                        .get("sourceRound")
                        .or_else(|| item.get("round"))
                        .and_then(Value::as_u64)
                        .is_some_and(|n| n > 0))
        }) {
            let fields = [
                "usageReceiptId",
                "taskId",
                "sourceRound",
                "round",
                "model",
                "provider_id",
                "providerId",
                "accountId",
                "subscriptionProvider",
                "requestTimestampMs",
                "pricingEvidence",
                "usage",
                "cost",
            ];
            let receipt_rows = rounds
                .iter()
                .map(|item| {
                    Value::Object(
                        fields
                            .iter()
                            .filter_map(|&field| {
                                item.get(field)
                                    .map(|value| (field.to_owned(), value.clone()))
                            })
                            .collect(),
                    )
                })
                .collect();
            let receipt_rows: Vec<Value> = receipt_rows;
            let receipt_rows = receipt_rows
                .into_iter()
                .map(|mut row| {
                    if let Some(usage) = row.get_mut("usage").and_then(Value::as_object_mut) {
                        usage.retain(|key, _| !key.starts_with('_'));
                    }
                    row
                })
                .collect();
            row.insert("apiRounds".to_owned(), Value::Array(receipt_rows));
        }
    }
    (has_usage || row.contains_key("apiRounds")).then_some(Value::Object(row))
}

fn timed_out() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "turn usage read deadline elapsed")
}

/// Push the usage row of one extracted Turn when its time is in the window.
fn push_extracted_turn_row(
    rows: &mut Vec<Value>,
    created_at: u64,
    projection: &Map<String, Value>,
    index: u64,
    window: (i64, i64),
) -> io::Result<()> {
    let time = effective_activity_timestamp(projection.get("timestamp"), created_at);
    // Zero is "no usable time": the caller places such a row by position.
    if time != 0 && !in_window(time, window) {
        return Ok(());
    }
    let timestamp = i64::try_from(time)
        .map_err(|_| invalid_data("turn usage time is outside the window domain"))?;
    if let Some(row) = usage_row(projection, index, Some(Value::from(timestamp))) {
        rows.push(row);
    }
    Ok(())
}

/// `(lane sequence, ordinal)` of every indexed Turn whose time is in the
/// window, or None when this lane predates the activity index.
fn indexed_selection(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    prefix: &[u8],
    lane_count: u64,
    window: (i64, i64),
    deadline_elapsed: &mut dyn FnMut() -> bool,
) -> io::Result<Option<Vec<(u64, u64)>>> {
    let (mut start, end) = EntityKey::prefix_range(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        TURN_ACTIVITY_INDEX_NAMESPACE,
        prefix,
    )?;
    let mut selected = Vec::new();
    let mut indexed_rows = 0_u64;
    for page in 0..MAX_SCAN_PAGES {
        if deadline_elapsed() {
            return Err(timed_out());
        }
        let rows = database.entity_scan(transaction, &start, &end, INDEX_PAGE_ROWS)?;
        if rows.is_empty() {
            break;
        }
        let row_count = rows.len();
        let continuation = after_key(
            &rows.last().expect("nonempty Turn activity page").0,
            transaction,
            TURN_ACTIVITY_INDEX_NAMESPACE,
        )?;
        for (key, encoded) in rows {
            let ordinal = key
                .key_bytes()
                .strip_prefix(prefix)
                .and_then(|suffix| <[u8; 8]>::try_from(suffix).ok())
                .map(u64::from_be_bytes)
                .ok_or_else(|| invalid_data("Turn activity index key is malformed"))?;
            let time = decode_activity_index_value(&encoded)?;
            if time == 0 || in_window(time, window) {
                selected.push((indexed_rows, ordinal));
            }
            indexed_rows += 1;
        }
        if row_count < INDEX_PAGE_ROWS {
            break;
        }
        if page + 1 == MAX_SCAN_PAGES {
            return Err(crate::resource_exhaustion::domain_bound(
                "Turn usage scan exceeds its page budget",
            ));
        }
        start = continuation;
    }
    if indexed_rows == lane_count {
        return Ok(Some(selected));
    }
    if indexed_rows != 0 {
        return Err(invalid_data(
            "Turn activity timestamp index count is inconsistent",
        ));
    }
    Ok(None)
}

/// Every Turn of a lane without activity index rows, read once in order.
fn legacy_rows(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    prefix: &[u8],
    window: (i64, i64),
    rows: &mut Vec<Value>,
    deadline_elapsed: &mut dyn FnMut() -> bool,
) -> io::Result<u64> {
    let (mut start, end) = EntityKey::prefix_range(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        TURN_LANE_INDEX_NAMESPACE,
        prefix,
    )?;
    let mut position = 0_u64;
    for page in 0..MAX_SCAN_PAGES {
        let entries = database.entity_scan(transaction, &start, &end, INDEX_PAGE_ROWS)?;
        if entries.is_empty() {
            break;
        }
        let entry_count = entries.len();
        let continuation = after_key(
            &entries.last().expect("nonempty Turn lane page").0,
            transaction,
            TURN_LANE_INDEX_NAMESPACE,
        )?;
        for (_, stored) in entries {
            if deadline_elapsed() {
                return Err(timed_out());
            }
            let (created_at, projection) =
                read_turn_usage_extract(database, transaction, &stored, 0)?;
            push_extracted_turn_row(rows, created_at, &projection, position, window)?;
            position += 1;
        }
        if entry_count < INDEX_PAGE_ROWS {
            break;
        }
        if page + 1 == MAX_SCAN_PAGES {
            return Err(crate::resource_exhaustion::domain_bound(
                "legacy Turn usage scan exceeds its page budget",
            ));
        }
        start = continuation;
    }
    Ok(position)
}

/// Usage rows of the main-lane Turns whose time is in `window`, or None when
/// the conversation has no main-lane Turn (a frozen transcript or none).
pub(crate) fn main_lane(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    window: (i64, i64),
    title_fallback_characters: usize,
    deadline_elapsed: &mut dyn FnMut() -> bool,
) -> io::Result<Option<MainLaneUsage>> {
    let prefix = lane_prefix(conversation_id, "main")?;
    let (lane_start, lane_end) = EntityKey::prefix_range(
        transaction.tenant_id(),
        transaction.owner_user_id(),
        TURN_LANE_INDEX_NAMESPACE,
        &prefix,
    )?;
    let Some((_, first)) = database
        .entity_scan(transaction, &lane_start, &lane_end, 1)?
        .into_iter()
        .next()
    else {
        return Ok(None);
    };
    let lane_state = read_lane_state(database, transaction, conversation_id, "main")?;
    let lane_count = lane_count_of(
        database,
        transaction,
        conversation_id,
        "main",
        lane_state.as_ref(),
    )?;
    if lane_count > MAX_LIST_ROWS as u64 {
        return Err(crate::resource_exhaustion::domain_bound(
            "Turn usage scan exceeds 10000 rows per conversation",
        ));
    }
    let title_fallback = if title_fallback_characters == 0 {
        String::new()
    } else {
        let (_, projection) =
            read_turn_usage_extract(database, transaction, &first, title_fallback_characters)?;
        content_prefix(&projection, title_fallback_characters)
    };
    let mut rows = Vec::new();
    // A lane without a maintained count predates the index: read it exactly.
    let selection = if lane_count == 0 {
        None
    } else {
        indexed_selection(
            database,
            transaction,
            &prefix,
            lane_count,
            window,
            deadline_elapsed,
        )?
    };
    let message_count = match selection {
        Some(selection) => {
            for (index, ordinal) in selection {
                if deadline_elapsed() {
                    return Err(timed_out());
                }
                let stored = database
                    .entity_get(
                        transaction,
                        &lane_index_key(transaction, conversation_id, "main", ordinal)?,
                    )?
                    .ok_or_else(|| invalid_data("Turn activity index has no lane entry"))?;
                let (created_at, projection) =
                    read_turn_usage_extract(database, transaction, &stored, 0)?;
                push_extracted_turn_row(&mut rows, created_at, &projection, index, window)?;
            }
            lane_count
        }
        None => {
            let read = legacy_rows(
                database,
                transaction,
                &prefix,
                window,
                &mut rows,
                deadline_elapsed,
            )?;
            if lane_count != 0 && read != lane_count {
                return Err(invalid_data("Turn lane count is inconsistent"));
            }
            read
        }
    };
    Ok(Some(MainLaneUsage {
        message_count,
        rows,
        title_fallback,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn append(
        database: &AuthorityDatabase,
        write: &mut AuthorityTransaction,
        ordinal: u64,
        actor: &str,
        projection: Value,
        created_at_ms: u64,
    ) {
        append_settled(
            database,
            write,
            &AppendSettledRequest {
                conversation_id: "usage-conversation".to_owned(),
                actor: actor.to_owned(),
                status: "completed".to_owned(),
                projection_json: serde_json::to_vec(&projection).unwrap(),
                projection_timestamp: None,
                settlement_json: b"{}".to_vec(),
                lane_id: "main".to_owned(),
                command_id: format!("usage-command-{ordinal}"),
                kind: "fixture".to_owned(),
                run_id: String::new(),
                turn_id: format!("usage-turn-{ordinal}"),
                attempt_id: None,
                created_at_ms,
                committed_at_ms: created_at_ms,
                defaults: TurnDefaults {
                    allow_create: false,
                    title: String::new(),
                    settings_json: b"{}".to_vec(),
                    created_at_ms,
                },
            },
        )
        .unwrap();
    }

    fn read(database: &AuthorityDatabase) -> io::Result<Option<MainLaneUsage>> {
        let mut read = database.begin(7, 11).unwrap();
        main_lane(
            database,
            &mut read,
            "usage-conversation",
            (150, 280),
            5,
            &mut || false,
        )
    }

    #[test]
    fn main_lane_usage_selects_window_rows_without_bodies_and_legacy_lanes_match() {
        let directory = tempfile::tempdir().unwrap();
        let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
        let mut write = database.begin_with_identity_claim_scopes(7, 11).unwrap();
        crate::conversation_header::create(
            &database,
            &mut write,
            &crate::conversation_header::CreateRequest {
                conversation_id: "usage-conversation".to_owned(),
                title: String::new(),
                settings_json: b"{}".to_vec(),
                created_at_ms: 1,
                updated_at_ms: 1,
                committed_at_ms: 1,
            },
        )
        .unwrap();
        append(
            &database,
            &mut write,
            0,
            "human",
            json!({"content": "first question", "timestamp": 100}),
            100,
        );
        append(
            &database,
            &mut write,
            1,
            "assistant",
            json!({
                "content": "x".repeat(20_000), "timestamp": 200,
                "usage": {"prompt_tokens": 7}, "apiRounds": [{"round": 1,
                    "usageReceiptId": "fixture-paid-call", "cost": {"costCny": 0.02},
                    "content": "do not project this"}],
                "model": "model-x", "providerId": "provider-y",
            }),
            200,
        );
        append(
            &database,
            &mut write,
            2,
            "assistant",
            json!({"timestamp": 300, "usage": {"prompt_tokens": 9}}),
            210,
        );
        // No projection time: the Turn's creation time places it.
        append(
            &database,
            &mut write,
            3,
            "assistant",
            json!({"usage": {"prompt_tokens": 11}}),
            260,
        );
        database.commit(write).unwrap();
        let expected = json!([
            {"index": 1, "timestamp": 200, "usage": {"prompt_tokens": 7},
             "apiRounds": [{"round": 1, "usageReceiptId": "fixture-paid-call",
                            "cost": {"costCny": 0.02}}],
             "model": "model-x", "providerId": "provider-y"},
            {"index": 3, "timestamp": 260, "usage": {"prompt_tokens": 11}},
        ]);

        let indexed = read(&database).unwrap().unwrap();
        assert_eq!(indexed.message_count, 4);
        assert_eq!(indexed.title_fallback, "first");
        assert_eq!(Value::Array(indexed.rows), expected);

        let mut remove = database.begin(7, 11).unwrap();
        for ordinal in 0..4 {
            let key = activity_index_key(&remove, "usage-conversation", ordinal).unwrap();
            database.entity_delete(&mut remove, key).unwrap();
        }
        database.commit(remove).unwrap();
        let legacy = read(&database).unwrap().unwrap();
        assert_eq!(legacy.message_count, 4);
        assert_eq!(Value::Array(legacy.rows), expected);

        let mut partial = database.begin(7, 11).unwrap();
        let key = activity_index_key(&partial, "usage-conversation", 0).unwrap();
        database
            .entity_put(&mut partial, key, encode_activity_index_value(100))
            .unwrap();
        database.commit(partial).unwrap();
        assert_eq!(
            read(&database).err().map(|error| error.kind()),
            Some(io::ErrorKind::InvalidData)
        );
    }

    #[test]
    fn usage_extract_skips_heavy_segments_and_matches_materialize_turn() {
        let directory = tempfile::tempdir().unwrap();
        let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
        let mut write = database.begin_with_identity_claim_scopes(7, 11).unwrap();
        crate::conversation_header::create(
            &database,
            &mut write,
            &crate::conversation_header::CreateRequest {
                conversation_id: "heavy-usage-conv".to_owned(),
                title: "Heavy Turn".to_owned(),
                settings_json: b"{}".to_vec(),
                created_at_ms: 1,
                updated_at_ms: 1,
                committed_at_ms: 1,
            },
        )
        .unwrap();
        let heavy_segments: Vec<Value> = (0..100)
            .map(|i| json!({"type": "text", "text": format!("seg-{i}-{}", "z".repeat(4096))}))
            .collect();
        let heavy_rounds: Vec<Value> = (0..20)
            .map(|i| json!({"round": i, "tool": "shell", "output": "a".repeat(8192)}))
            .collect();
        let proj = json!({
            "content": "y".repeat(65_536),
            "thinking": "t".repeat(32_768),
            "segments": heavy_segments,
            "toolRounds": heavy_rounds,
            "timestamp": 250,
            "model": "claude-opus-4-6",
            "providerId": "anthropic",
            "usage": {"prompt_tokens": 12345, "completion_tokens": 678},
            "apiRounds": [
                {"round": 1, "model": "claude-opus-4-6", "usageReceiptId": "rcpt-1", "usage": {"prompt_tokens": 12345}, "cost": {"costUsd": 0.42}, "rawDump": "x".repeat(4096)}
            ],
        });
        append_settled(
            &database,
            &mut write,
            &AppendSettledRequest {
                conversation_id: "heavy-usage-conv".to_owned(),
                actor: "assistant".to_owned(),
                status: "completed".to_owned(),
                projection_json: serde_json::to_vec(&proj).unwrap(),
                projection_timestamp: None,
                settlement_json: b"{}".to_vec(),
                lane_id: "main".to_owned(),
                command_id: "heavy-cmd-1".to_owned(),
                kind: "fixture".to_owned(),
                run_id: String::new(),
                turn_id: "heavy-turn-1".to_owned(),
                attempt_id: None,
                created_at_ms: 250,
                committed_at_ms: 250,
                defaults: TurnDefaults {
                    allow_create: false,
                    title: String::new(),
                    settings_json: b"{}".to_vec(),
                    created_at_ms: 250,
                },
            },
        )
        .unwrap();
        database.commit(write).unwrap();

        let mut tx = database.begin(7, 11).unwrap();
        let key = lane_index_key(&tx, "heavy-usage-conv", "main", 0).unwrap();
        let stored = database.entity_get(&mut tx, &key).unwrap().unwrap();
        let full = materialize_turn(&database, &mut tx, &stored).unwrap();
        let (created_fast, extracted) =
            read_turn_usage_extract(&database, &mut tx, &stored, 0).unwrap();
        assert_eq!(
            created_fast,
            full.get("createdAt").and_then(Value::as_u64).unwrap_or(0)
        );
        assert_eq!(extracted.get("timestamp"), Some(&json!(250)));
        assert_eq!(
            extracted.get("model").and_then(Value::as_str),
            Some("claude-opus-4-6")
        );
        assert_eq!(
            extracted.get("providerId").and_then(Value::as_str),
            Some("anthropic")
        );
        assert_eq!(
            extracted.get("usage"),
            Some(&json!({"prompt_tokens": 12345, "completion_tokens": 678}))
        );
        let rounds = extracted
            .get("apiRounds")
            .and_then(Value::as_array)
            .unwrap();
        assert_eq!(rounds.len(), 1);
        assert_eq!(rounds[0]["usageReceiptId"], "rcpt-1");
        assert!(rounds[0].get("rawDump").is_none());
        assert!(extracted.get("segments").is_none());
        assert!(extracted.get("toolRounds").is_none());
    }

    #[test]
    #[ignore = "explicit release benchmark: read_turn_usage_extract vs full materialize_turn on multi-MB turn"]
    fn bench_usage_extract_vs_materialize_multimb_turn() {
        let directory = tempfile::tempdir().unwrap();
        let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
        let mut write = database.begin_with_identity_claim_scopes(7, 11).unwrap();
        crate::conversation_header::create(
            &database,
            &mut write,
            &crate::conversation_header::CreateRequest {
                conversation_id: "bench-heavy-conv".to_owned(),
                title: "Heavy Bench".to_owned(),
                settings_json: b"{}".to_vec(),
                created_at_ms: 1,
                updated_at_ms: 1,
                committed_at_ms: 1,
            },
        )
        .unwrap();
        let heavy_segments: Vec<Value> = (0..250)
            .map(|i| json!({"type": "text", "id": format!("s-{i}"), "text": "b".repeat(8192)}))
            .collect();
        let proj = json!({
            "content": "c".repeat(262_144),
            "segments": heavy_segments,
            "timestamp": 500,
            "model": "claude-opus-4-6",
            "providerId": "anthropic",
            "usage": {"prompt_tokens": 50_000, "completion_tokens": 2_000},
            "apiRounds": [{"round": 1, "usageReceiptId": "r-1", "cost": {"costUsd": 1.25}}],
        });
        let raw_bytes = serde_json::to_vec(&proj).unwrap();
        let raw_len = raw_bytes.len();
        append_settled(
            &database,
            &mut write,
            &AppendSettledRequest {
                conversation_id: "bench-heavy-conv".to_owned(),
                actor: "assistant".to_owned(),
                status: "completed".to_owned(),
                projection_json: raw_bytes,
                projection_timestamp: None,
                settlement_json: b"{}".to_vec(),
                lane_id: "main".to_owned(),
                command_id: "heavy-bench-cmd".to_owned(),
                kind: "fixture".to_owned(),
                run_id: String::new(),
                turn_id: "heavy-bench-turn".to_owned(),
                attempt_id: None,
                created_at_ms: 500,
                committed_at_ms: 500,
                defaults: TurnDefaults {
                    allow_create: false,
                    title: String::new(),
                    settings_json: b"{}".to_vec(),
                    created_at_ms: 500,
                },
            },
        )
        .unwrap();
        database.commit(write).unwrap();

        let mut tx = database.begin(7, 11).unwrap();
        let key = lane_index_key(&tx, "bench-heavy-conv", "main", 0).unwrap();
        let stored = database.entity_get(&mut tx, &key).unwrap().unwrap();
        let iters = 50usize;
        let t_full = std::time::Instant::now();
        for _ in 0..iters {
            let full = materialize_turn(&database, &mut tx, &stored).unwrap();
            std::hint::black_box(full);
        }
        let full_ms = t_full.elapsed().as_secs_f64() * 1000.0 / iters as f64;

        let t_fast = std::time::Instant::now();
        for _ in 0..iters {
            let fast = read_turn_usage_extract(&database, &mut tx, &stored, 0).unwrap();
            std::hint::black_box(fast);
        }
        let fast_ms = t_fast.elapsed().as_secs_f64() * 1000.0 / iters as f64;
        println!(
            "BENCH_USAGE_EXTRACT_MULTIMB payload_bytes={raw_len} materialize_turn_ms={full_ms:.3} usage_extract_ms={fast_ms:.3} speedup={:.2}x",
            full_ms / fast_ms.max(0.001)
        );
    }
}
