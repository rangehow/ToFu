//! Owner-scoped subscription analytics from native conversation projections.
//! Storage reads are chunked into bounded pipeline batches through the shared route storage port.

use super::NativeRoutes;
use crate::routes::now_millis;
use serde_json::{json, Map, Value};
use tofu_oauth::account_usage::{compile_conversation_turns, MAX_CONVERSATIONS};

/// Fixed protocol pipeline batch size matching the storage framing budget so
/// scanning hundreds of conversations never saturates `tofu-db` with one giant
/// simultaneous burst of `conversation.turn_usage` queries.
pub(crate) const TURN_USAGE_BATCH_SIZE: usize = 64;

pub(super) struct ConversationUsage {
    pub(super) compiled: Vec<Value>,
    pub(super) conversations_scanned: usize,
}

pub(super) async fn load_conversation_usage(
    routes: &NativeRoutes,
    owner: i64,
) -> Option<ConversationUsage> {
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

    let requests = rows
        .iter()
        .map(|row| {
            let id = row
                .get("id")
                .or_else(|| row.get("metadata").and_then(|meta| meta.get("id")))?
                .as_str()
                .filter(|id| !id.is_empty())?;
            Some(Map::from_iter([
                ("user_id".to_owned(), json!(owner)),
                ("conv_id".to_owned(), json!(id)),
                ("timestamp_gte".to_owned(), json!(0)),
                ("timestamp_lt".to_owned(), json!(end)),
                ("title_fallback_characters".to_owned(), json!(0)),
            ]))
        })
        .collect::<Option<Vec<_>>>()?;

    if requests.is_empty() {
        return Some(ConversationUsage {
            compiled: Vec::new(),
            conversations_scanned: 0,
        });
    }

    let mut compiled = Vec::with_capacity(requests.len());
    let mut conversations_scanned = 0usize;

    for chunk in requests.chunks(TURN_USAGE_BATCH_SIZE) {
        match routes
            .query_many("conversation.turn_usage", chunk.to_vec())
            .await
        {
            Ok(projections) => {
                for projection in projections {
                    if projection.is_null() {
                        continue;
                    }
                    let turns = projection.get("turns")?.as_array()?;
                    compiled.push(compile_conversation_turns(turns));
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
