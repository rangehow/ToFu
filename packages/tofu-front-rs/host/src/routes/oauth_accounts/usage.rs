//! Owner-scoped subscription analytics from native conversation projections.
//! Storage reads are pipelined through the shared route storage port.

use super::NativeRoutes;
use crate::routes::now_millis;
use serde_json::{json, Map, Value};
use tofu_oauth::account_usage::{
    aggregate_subscription_usage, compile_conversation_turns, MAX_CONVERSATIONS,
};

pub(super) async fn subscription_usage(
    routes: &NativeRoutes,
    owner: i64,
    tenant: &str,
    plan_ids: &[String],
) -> Option<Value> {
    // These conversation analytics reads carry an owner scope. An explicitly
    // tenant-bound principal requires a tenant-scoped analytics authority.
    if !tenant.is_empty() {
        return None;
    }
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
    let projections = routes
        .query_many("conversation.turn_usage", requests)
        .await
        .ok()?;
    let compiled = projections
        .iter()
        .filter(|projection| !projection.is_null())
        .map(|projection| {
            projection
                .get("turns")?
                .as_array()
                .map(|turns| compile_conversation_turns(turns))
        })
        .collect::<Option<Vec<_>>>()?;
    Some(aggregate_subscription_usage(&compiled, plan_ids, rows.len()))
}
