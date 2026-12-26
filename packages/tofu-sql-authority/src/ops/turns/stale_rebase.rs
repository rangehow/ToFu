//! OCC rebase for stale `turn.event.record` and `turn.event.record_batch`
//! projection patches, matching `tofu-db`'s `rebase_stale_turn_event_ir`
//! semantics (`packages/tofu-db/src/semantic_executor/mod.rs`).
//!
//! Only contiguous `+1` projection patches for the Turn's current live
//! attempt whose carried task-event sequences are completely uncommitted in
//! `storage_events` are eligible. Dead/settled attempts, superseded attempts,
//! already-committed sequences (lost-ACK replays), non-contiguous batches, and
//! future revisions keep failing with `turn_projection_stale` (or `applied: false`
//! for settled/superseded attempts).

use std::borrow::Cow;

use serde_json::{json, Value};

use super::core::Obj;
use crate::error::OpResult;
use crate::params;
use crate::payload::get;
use crate::session::Session;

fn exact_nonnegative_int(value: Option<&Value>) -> Option<i64> {
    match value {
        Some(Value::Number(number)) if !number.is_f64() => number.as_i64().filter(|n| *n >= 0),
        _ => None,
    }
}

/// Current projection revision of the live Turn owned by `(user_id, attempt_id)`.
/// Returns `Ok(None)` when the attempt does not exist, is no longer live
/// (`pending`/`running`), belongs to another user, or has been superseded as
/// the Turn's `current_attempt_id`.
pub(super) fn live_turn_projection_revision(
    session: &Session<'_>,
    user_id: i64,
    attempt_id: &str,
) -> OpResult<Option<i64>> {
    let Some(row) = session.fetch_one(
        "SELECT a.status AS attempt_status, t.user_id, t.current_attempt_id, t.projection_revision \
         FROM storage_generation_attempts a \
         JOIN storage_conversation_turns t ON t.turn_id = a.turn_id \
         WHERE a.attempt_id = ?",
        &params![attempt_id],
    )?
    else {
        return Ok(None);
    };
    if !matches!(row.text("attempt_status").as_str(), "pending" | "running") {
        return Ok(None);
    }
    if row.int("user_id")? != user_id || row.get("current_attempt_id").as_str() != Some(attempt_id) {
        return Ok(None);
    }
    Ok(Some(row.int("projection_revision")?))
}

/// Returns `Ok(true)` iff `task_event` carries at least one well-formed event
/// row (`task_event["preceding_events"]` + `task_event` itself) and NONE of
/// those `(task_id, sequence)` pairs already exist in `storage_events`.
fn carried_task_events_uncommitted(session: &Session<'_>, task_event: &Value) -> OpResult<bool> {
    let Some(carrier) = task_event.as_object() else {
        return Ok(false);
    };
    let preceding: &[Value] = match carrier.get("preceding_events") {
        None | Some(Value::Null) => &[],
        Some(Value::Array(rows)) => rows.as_slice(),
        Some(_) => return Ok(false),
    };
    let mut has_event = false;
    for row in preceding.iter().chain(std::iter::once(task_event)) {
        let Some(row_obj) = row.as_object() else {
            return Ok(false);
        };
        let Some(task_id) = row_obj.get("task_id").and_then(Value::as_str).filter(|id| !id.is_empty()) else {
            return Ok(false);
        };
        let Some(sequence) = exact_nonnegative_int(row_obj.get("sequence")) else {
            return Ok(false);
        };
        has_event = true;
        let exists = session.fetch_one(
            "SELECT 1 FROM storage_events WHERE task_id = ? AND sequence = ?",
            &params![task_id, sequence],
        )?;
        if exists.is_some() {
            return Ok(false);
        }
    }
    Ok(has_event)
}

/// Rebase one stale `turn.event.record` projection patch onto the live Turn's
/// `old_revision -> new_revision` window. Caller has already verified that the
/// attempt is live, owns the Turn for `user_id`, and passed claim/carrier fences.
pub(super) fn rebase_stale_single_patch(
    session: &Session<'_>,
    task_event: &Value,
    patch: &Obj,
    old_revision: i64,
    new_revision: i64,
) -> OpResult<Option<Value>> {
    let Some(base_revision) = exact_nonnegative_int(patch.get("baseRevision")) else {
        return Ok(None);
    };
    let Some(target_revision) = exact_nonnegative_int(patch.get("targetRevision")) else {
        return Ok(None);
    };
    if base_revision >= old_revision || base_revision.checked_add(1) != Some(target_revision) {
        return Ok(None);
    }
    if !carried_task_events_uncommitted(session, task_event)? {
        return Ok(None);
    }
    let mut cloned = patch.clone();
    cloned.insert("baseRevision".into(), json!(old_revision));
    cloned.insert("targetRevision".into(), json!(new_revision));
    Ok(Some(Value::Object(cloned)))
}

/// Inspect a validated `turn.event.record_batch` entry list: when every entry
/// carries a contiguous `+1` projection patch chain starting strictly behind
/// the live attempt's `projection_revision` and every carried task-event
/// sequence across all entries is uncommitted, return cloned entries rebased
/// atomically onto `[live_revision, live_revision + entries.len()]`.
/// Otherwise return the original entries unmodified so standard validation and
/// `turn_projection_stale` / `applied: false` / claim-fence semantics apply.
pub(super) fn maybe_rebase_stale_batch<'a>(
    session: &Session<'_>,
    user_id: i64,
    attempt_id: &str,
    entries: &'a [Value],
) -> OpResult<Cow<'a, [Value]>> {
    let Some(first_base) = contiguous_batch_base_revision(entries, attempt_id) else {
        return Ok(Cow::Borrowed(entries));
    };
    let Some(live_revision) = live_turn_projection_revision(session, user_id, attempt_id)? else {
        return Ok(Cow::Borrowed(entries));
    };
    if live_revision <= first_base {
        return Ok(Cow::Borrowed(entries));
    }
    let mut has_task_event = false;
    for entry in entries {
        let Some(entry_obj) = entry.as_object() else {
            return Ok(Cow::Borrowed(entries));
        };
        if !carried_task_events_uncommitted(session, get(entry_obj, "task_event"))? {
            return Ok(Cow::Borrowed(entries));
        }
        has_task_event = true;
    }
    if !has_task_event {
        return Ok(Cow::Borrowed(entries));
    }
    let mut rebased = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        let Some(offset) = i64::try_from(index).ok() else {
            return Ok(Cow::Borrowed(entries));
        };
        let Some(base) = live_revision.checked_add(offset) else {
            return Ok(Cow::Borrowed(entries));
        };
        let Some(target) = base.checked_add(1) else {
            return Ok(Cow::Borrowed(entries));
        };
        let mut cloned_entry = entry.clone();
        let Some(patch) =
            cloned_entry.as_object_mut().and_then(|map| map.get_mut("projection_patch")).and_then(Value::as_object_mut)
        else {
            return Ok(Cow::Borrowed(entries));
        };
        patch.insert("baseRevision".into(), json!(base));
        patch.insert("targetRevision".into(), json!(target));
        rebased.push(cloned_entry);
    }
    Ok(Cow::Owned(rebased))
}

fn contiguous_batch_base_revision(entries: &[Value], expected_attempt_id: &str) -> Option<i64> {
    let mut first_base: Option<i64> = None;
    let mut count = 0_i64;
    for entry in entries {
        let entry_obj = entry.as_object()?;
        if entry_obj.get("attempt_id").and_then(Value::as_str) != Some(expected_attempt_id) {
            return None;
        }
        let patch = entry_obj.get("projection_patch").and_then(Value::as_object)?;
        let base = exact_nonnegative_int(patch.get("baseRevision"))?;
        let target = exact_nonnegative_int(patch.get("targetRevision"))?;
        let expected_base = match first_base {
            Some(first) => first.checked_add(count)?,
            None => {
                first_base = Some(base);
                base
            }
        };
        if base != expected_base || base.checked_add(1) != Some(target) {
            return None;
        }
        count = count.checked_add(1)?;
    }
    first_base
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_session() -> rusqlite::Connection {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        let session = Session::new(&conn, "test", None, true);
        crate::schema::initialize_schema(&session).unwrap();
        conn
    }

    #[test]
    fn live_turn_projection_revision_enforces_status_owner_and_current_attempt() {
        let conn = test_session();
        conn.execute_batch(
            "INSERT INTO storage_conversation_turns \
             (turn_id, conversation_id, user_id, lane_id, ordinal, actor, kind, status, current_attempt_id, projection_json, projection_revision, created_at, updated_at) \
             VALUES ('t1', 'c1', 11, 'main', 1, 'assistant', 'reply', 'running', 'a1', X'7B7D', 7, 1, 1); \
             INSERT INTO storage_generation_attempts \
             (attempt_id, turn_id, conversation_id, command_id, task_id, operation, status, base_projection_revision, created_at) \
             VALUES ('a1', 't1', 'c1', 'cmd-1', '', 'reply', 'running', 0, 1), \
                    ('a-old', 't1', 'c1', 'cmd-2', '', 'reply', 'running', 0, 1), \
                    ('a-done', 't1', 'c1', 'cmd-3', '', 'reply', 'completed', 0, 1);",
        )
        .unwrap();
        let session = Session::new(&conn, "test", None, true);
        assert_eq!(live_turn_projection_revision(&session, 11, "a1").unwrap(), Some(7));
        assert_eq!(live_turn_projection_revision(&session, 99, "a1").unwrap(), None);
        assert_eq!(live_turn_projection_revision(&session, 11, "a-old").unwrap(), None);
        assert_eq!(live_turn_projection_revision(&session, 11, "a-done").unwrap(), None);
        assert_eq!(live_turn_projection_revision(&session, 11, "missing").unwrap(), None);
    }
}
