//! Preserve committed steer records across ordinary Worker projection replacement.

use serde_json::{Map, Value};

const COMMITTED_STEER_RECORDS: &str = "_userSteerInjects";

pub fn has_committed_records(projection: &Map<String, Value>) -> bool {
    projection
        .get(COMMITTED_STEER_RECORDS)
        .and_then(Value::as_array)
        .is_some_and(|records| !records.is_empty())
}

pub fn preserve_omitted_records(
    previous: &Map<String, Value>,
    candidate: &mut Map<String, Value>,
) -> bool {
    if candidate.contains_key(COMMITTED_STEER_RECORDS) || !has_committed_records(previous) {
        return false;
    }
    candidate.insert(
        COMMITTED_STEER_RECORDS.into(),
        previous[COMMITTED_STEER_RECORDS].clone(),
    );
    true
}
