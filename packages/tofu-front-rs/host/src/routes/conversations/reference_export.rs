//! Serve the canonical owner-scoped conversation reference projection over HTTP.

use crate::routes::{NativeRoutes, RouteStorageError};
use serde_json::{json, Value};
use tofu_business_domains::conv_ref::reference::{read_reference, ReadError};

fn read_error(code: &str, message: &str) -> RouteStorageError {
    RouteStorageError::new(code, message, false, None, Some("conversation.get".into()))
}

pub(super) async fn render(
    routes: &NativeRoutes,
    owner: i64,
    conversation_id: &str,
    include_details: bool,
) -> Result<Option<Value>, RouteStorageError> {
    let store = routes.store_arc();
    let conversation_id = conversation_id.to_owned();
    tokio::task::spawn_blocking(move || {
        read_reference(&conversation_id, include_details, |window, before| {
            let mut payload = json!({
                "conv_id":conversation_id,"user_id":owner,
                "derive_messages":true,"message_window":window,
            });
            if let Some(before) = before {
                payload["before_sequence"] = json!(before);
            }
            store.query(
                "conversation.get",
                payload.as_object().expect("conversation read"),
            )
        })
        .map(|reference| reference.map(|reference| Value::String(reference.text)))
        .map_err(|error| match error {
            ReadError::Storage(error) => error,
            ReadError::Malformed => read_error(
                "database_protocol_error",
                "conversation reference projection is malformed",
            ),
            ReadError::Changed => read_error(
                "database_conflict",
                "conversation transcript changed during a windowed read",
            ),
        })
    })
    .await
    .map_err(|_| {
        read_error(
            "database_unavailable",
            "conversation reference storage worker stopped",
        )
    })?
}
