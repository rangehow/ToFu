//! Owner-scoped subscription analytics from native conversation projections.
//! Storage reads are chunked into bounded pipeline batches through the shared
//! route storage port, coalesced per owner, and backed by an exact-invalidation
//! `(conv_id, rev, updated_at)` cache so unchanged conversations are never
//! rescanned.

use super::NativeRoutes;
use crate::routes::now_millis;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use tofu_oauth::account_usage::{compile_conversation_turns, MAX_CONVERSATIONS};

/// Fixed protocol pipeline batch size matching the storage framing budget so
/// scanning hundreds of conversations never saturates `tofu-db` with one giant
/// simultaneous burst of `conversation.turn_usage` queries.
pub(crate) const TURN_USAGE_BATCH_SIZE: usize = 64;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct RevisionStamp {
    rev: u64,
    updated_at: i64,
}

#[derive(Default)]
struct OwnerUsageState {
    /// Per-conversation exact compiled turn usage keyed by `conv_id`.
    /// An entry is reused if and only if the conversation's `(rev, updated_at)`
    /// stamp matches the latest `conversation.list` projection.
    entries: HashMap<String, (RevisionStamp, Option<Value>)>,
}

/// Instance-scoped exact-invalidation cache + per-owner single-flight gate for
/// `conversation.turn_usage` scans.
#[derive(Default)]
pub(crate) struct UsageCache {
    gates: Mutex<HashMap<i64, Arc<tokio::sync::Mutex<OwnerUsageState>>>>,
}

impl UsageCache {
    fn owner_gate(&self, owner: i64) -> Arc<tokio::sync::Mutex<OwnerUsageState>> {
        let mut guard = self.gates.lock().unwrap_or_else(|e| e.into_inner());
        Arc::clone(guard.entry(owner).or_default())
    }
}

pub(super) struct ConversationUsage {
    pub(super) compiled: Vec<Value>,
    pub(super) conversations_scanned: usize,
}

fn extract_revision_stamp(row: &Value) -> Option<RevisionStamp> {
    let meta = row.get("metadata").and_then(Value::as_object);
    let rev = row
        .get("rev")
        .or_else(|| row.get("revision"))
        .or_else(|| meta.and_then(|m| m.get("rev").or_else(|| m.get("revision"))))
        .and_then(Value::as_u64)?;
    let updated_at = row
        .get("updatedAt")
        .or_else(|| row.get("updated_at"))
        .or_else(|| meta.and_then(|m| m.get("updatedAt").or_else(|| m.get("updated_at"))))
        .and_then(Value::as_i64)
        .filter(|&ts| ts > 0)?;
    Some(RevisionStamp { rev, updated_at })
}

fn row_is_provably_empty(row: &Value) -> bool {
    let meta = row.get("metadata").and_then(Value::as_object);
    let count = row
        .get("msg_count")
        .or_else(|| row.get("msgCount"))
        .or_else(|| row.get("message_count"))
        .or_else(|| {
            meta.and_then(|m| {
                m.get("msg_count")
                    .or_else(|| m.get("msgCount"))
                    .or_else(|| m.get("message_count"))
            })
        })
        .and_then(Value::as_u64);
    count == Some(0)
}

pub(super) async fn load_conversation_usage(
    routes: &NativeRoutes,
    owner: i64,
) -> Option<ConversationUsage> {
    let gate = routes.oauth_usage_cache.owner_gate(owner);
    let mut state = gate.lock().await;

    let end = now_millis() + 1;
    let list = Map::from_iter([
        ("user_id".to_owned(), json!(owner)),
        ("updated_at_gte".to_owned(), json!(0)),
        ("created_at_lt".to_owned(), json!(end)),
        ("order_by".to_owned(), json!("updated_at_desc")),
        ("include_messages".to_owned(), json!(false)),
        ("settings_keys".to_owned(), json!([])),
        ("limit".to_owned(), json!(MAX_CONVERSATIONS)),
    ]);
    let result = routes.query("conversation.list", list).await.ok()?;
    let rows = match &result {
        Value::Array(rows) => rows.as_slice(),
        Value::Object(row) => row
            .get("conversations")
            .or_else(|| row.get("items"))?
            .as_array()?
            .as_slice(),
        Value::Null => &[],
        _ => return None,
    };

    let mut live_ids = HashSet::with_capacity(rows.len());
    let mut compiled = Vec::with_capacity(rows.len());
    let mut conversations_scanned = 0usize;
    let mut misses: Vec<(String, Option<RevisionStamp>, Map<String, Value>)> = Vec::new();

    for row in rows {
        let id = row
            .get("id")
            .or_else(|| row.get("metadata").and_then(|meta| meta.get("id")))?
            .as_str()
            .filter(|id| !id.is_empty())?;
        live_ids.insert(id.to_owned());

        let stamp = extract_revision_stamp(row);
        if row_is_provably_empty(row) {
            if let Some(stamp) = stamp {
                state.entries.insert(id.to_owned(), (stamp, None));
            }
            conversations_scanned += 1;
            continue;
        }
        if let Some(stamp) = stamp {
            if let Some((cached_stamp, cached_compiled)) = state.entries.get(id) {
                if *cached_stamp == stamp {
                    if let Some(val) = cached_compiled {
                        compiled.push(val.clone());
                    }
                    conversations_scanned += 1;
                    continue;
                }
            }
        }

        let req = Map::from_iter([
            ("user_id".to_owned(), json!(owner)),
            ("conv_id".to_owned(), json!(id)),
            ("timestamp_gte".to_owned(), json!(0)),
            ("timestamp_lt".to_owned(), json!(end)),
            ("title_fallback_characters".to_owned(), json!(0)),
        ]);
        misses.push((id.to_owned(), stamp, req));
    }

    // Prune deleted conversations from the exact cache.
    state.entries.retain(|id, _| live_ids.contains(id));

    if misses.is_empty() {
        return Some(ConversationUsage {
            compiled,
            conversations_scanned,
        });
    }

    for chunk in misses.chunks(TURN_USAGE_BATCH_SIZE) {
        let payloads: Vec<Map<String, Value>> =
            chunk.iter().map(|(_, _, req)| req.clone()).collect();
        match routes.query_many("conversation.turn_usage", payloads).await {
            Ok(projections) => {
                for ((conv_id, stamp, _), projection) in chunk.iter().zip(projections) {
                    if projection.is_null() {
                        if let Some(stamp) = stamp {
                            state.entries.insert(conv_id.clone(), (*stamp, None));
                        }
                        continue;
                    }
                    let turns = projection.get("turns")?.as_array()?;
                    let compiled_row = compile_conversation_turns(turns);
                    if let Some(stamp) = stamp {
                        state
                            .entries
                            .insert(conv_id.clone(), (*stamp, Some(compiled_row.clone())));
                    }
                    compiled.push(compiled_row);
                }
                conversations_scanned += chunk.len();
            }
            Err(err)
                if err.code == "deadline_elapsed"
                    || err.code.contains("timeout")
                    || err.retryable =>
            {
                if conversations_scanned == 0 {
                    return None;
                }
                break;
            }
            Err(_) => return None,
        }
    }

    Some(ConversationUsage {
        compiled,
        conversations_scanned,
    })
}
