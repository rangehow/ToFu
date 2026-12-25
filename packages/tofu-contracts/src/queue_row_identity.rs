//! Durable queue-row instance identity, drain command scope, and authoritative
//! drain presentation identity shared by both storage authorities and the
//! engine's queue drain.
//!
//! Deterministic queue IDs (`lead-inbox-wake:{target}`, `q:<hash>`) are
//! intentionally reused across cycles. Every enqueued row therefore carries a
//! persisted `rowInstanceId`; rows written before that identity existed receive
//! a persisted `legacy:`-prefixed identity atomically on first dequeue. The
//! prefix preserves provenance across retries and mixed old/new writers so the
//! engine only probes the legacy `queue-drain:{queue_id}` command for rows that
//! predate persisted identity.

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

/// Storage receipt command-ID ceiling (UTF-8 bytes) shared with storage.v1.
pub const MAX_QUEUE_DRAIN_COMMAND_ID_BYTES: usize = 200;
/// Prefix of an identity assigned to a pre-identity row on first dequeue.
pub const LEGACY_ROW_INSTANCE_PREFIX: &str = "legacy:";
const SHA256_HEX_BYTES: usize = 64;
const U64_MAX_DECIMAL_BYTES: usize = "18446744073709551615".len();

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}

fn valid_command_id(candidate: &str, max_bytes: usize) -> bool {
    !candidate.is_empty()
        && candidate.len() <= max_bytes
        && !candidate.bytes().any(|b| b.is_ascii_control())
}

fn bounded_scoped_command_id(
    kind: &str,
    owner_user_id: u64,
    candidate: String,
    canonical_payload_bytes: &[u8],
    max_bytes: usize,
) -> String {
    if valid_command_id(&candidate, max_bytes) {
        return candidate;
    }
    let max_safe_kind_bytes = max_bytes
        .saturating_sub(1)
        .saturating_sub(U64_MAX_DECIMAL_BYTES)
        .saturating_sub(1)
        .saturating_sub(SHA256_HEX_BYTES);
    let digest = sha256_hex(canonical_payload_bytes);
    let safe_kind = if !kind.is_empty()
        && kind.len() <= max_safe_kind_bytes
        && !kind.bytes().any(|b| b.is_ascii_control())
    {
        kind
    } else {
        "cmd"
    };
    format!("{safe_kind}:{owner_user_id}:{digest}")
}

/// Persist an identity for a pre-identity row dequeued for the first time.
pub fn legacy_row_instance_id(random_simple: &str) -> String {
    format!("{LEGACY_ROW_INSTANCE_PREFIX}{random_simple}")
}

/// True when a persisted identity was assigned to a pre-identity queue row.
pub fn is_legacy_row_instance(row_instance_id: &str) -> bool {
    row_instance_id
        .strip_prefix(LEGACY_ROW_INSTANCE_PREFIX)
        .is_some_and(|suffix| !suffix.is_empty())
}

/// Command-scope token embedding one durable row instance identity.
pub fn drain_command_scope(row_instance_id: &str) -> String {
    format!("row:{row_instance_id}")
}

/// Authoritative deterministic `turn.create_pair` command ID for one durable
/// queue-row instance. Preserves the readable candidate when it fits the
/// receipt bound; otherwise hashes the canonical `[kind, owner, conversation,
/// queue, scope]` array exactly like `bounded_receipt_command_id`.
pub fn drain_command_id(
    owner_user_id: u64,
    conversation_id: &str,
    queue_id: &str,
    row_instance_id: &str,
) -> String {
    let scope = drain_command_scope(row_instance_id);
    let candidate = format!("queue-drain:{queue_id}:{scope}");
    if valid_command_id(&candidate, MAX_QUEUE_DRAIN_COMMAND_ID_BYTES) {
        return candidate;
    }
    let parts = Value::Array(vec![
        Value::String("queue-drain".to_owned()),
        Value::from(owner_user_id),
        Value::String(conversation_id.to_owned()),
        Value::String(queue_id.to_owned()),
        Value::String(scope),
    ]);
    let encoded = serde_json::to_vec(&parts).unwrap_or_default();
    bounded_scoped_command_id(
        "queue-drain",
        owner_user_id,
        candidate,
        &encoded,
        MAX_QUEUE_DRAIN_COMMAND_ID_BYTES,
    )
}

/// Authoritative drain command ID for a queued row payload: an explicit
/// caller `_msgId` (up to the 256-character contract bound, preserved whole
/// even for long IDs) wins; otherwise the persisted row instance scopes it.
/// Returns `None` when neither exists (pre-identity snapshot row).
pub fn drain_command_id_for_payload(
    owner_user_id: u64,
    conversation_id: &str,
    queue_id: &str,
    row_instance_id: Option<&str>,
    payload: &Map<String, Value>,
) -> Option<String> {
    if let Some(explicit) = payload
        .get("_msgId")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty() && value.chars().count() <= 256)
    {
        return Some(explicit.to_owned());
    }
    let row_instance_id = row_instance_id.filter(|value| !value.is_empty())?;
    Some(drain_command_id(
        owner_user_id,
        conversation_id,
        queue_id,
        row_instance_id,
    ))
}

/// Stable presentation identity of the input Turn that draining this queued
/// row creates (`turn.create_pair` default `{command_id}:input`). The full
/// authoritative command ID is kept, including long caller `_msgId` values.
pub fn drain_presentation_id(command_id: &str) -> String {
    format!("{command_id}:input")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn drain_command_id_preserves_existing_scoped_shape_and_distinguishes_instances() {
        let first = drain_command_id(7, "conv-1", "q-1", "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        assert_eq!(
            first,
            "queue-drain:q-1:row:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        );
        let second = drain_command_id(7, "conv-1", "q-1", "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
        assert_ne!(first, second);
    }

    #[test]
    fn long_queue_and_instance_ids_stay_bounded_but_full_ids_keep_presentation() {
        let long_queue = "q".repeat(220);
        let long_instance = "i".repeat(80);
        let hashed = drain_command_id(7, "conv-1", &long_queue, &long_instance);
        assert!(hashed.len() <= MAX_QUEUE_DRAIN_COMMAND_ID_BYTES);
        assert!(hashed.starts_with("queue-drain:7:"));
        let payload = json!({"_msgId": "m".repeat(256)})
            .as_object()
            .unwrap()
            .clone();
        let command_id = drain_command_id_for_payload(7, "conv-1", "q-1", None, &payload).unwrap();
        assert_eq!(command_id.chars().count(), 256);
        let presentation = drain_presentation_id(&command_id);
        assert_eq!(presentation, format!("{}:input", "m".repeat(256)));
        assert!(presentation.chars().count() <= 512);
    }

    #[test]
    fn legacy_prefix_marks_assigned_pre_identity_rows_across_retries() {
        let assigned = legacy_row_instance_id("0123456789abcdef0123456789abcdef");
        assert!(is_legacy_row_instance(&assigned));
        assert!(!is_legacy_row_instance("0123456789abcdef0123456789abcdef"));
        assert!(!is_legacy_row_instance("legacy:"));
        assert_eq!(drain_command_scope(&assigned), format!("row:{assigned}"));
    }

    #[test]
    fn payload_resolution_prefers_explicit_msg_id_then_row_identity() {
        let empty = Map::new();
        assert_eq!(
            drain_command_id_for_payload(7, "c", "q", None, &empty),
            None
        );
        assert_eq!(
            drain_command_id_for_payload(7, "c", "q", Some("instance"), &empty),
            Some(drain_command_id(7, "c", "q", "instance"))
        );
        let explicit = json!({"_msgId": "msg-1"}).as_object().unwrap().clone();
        assert_eq!(
            drain_command_id_for_payload(7, "c", "q", Some("instance"), &explicit),
            Some("msg-1".to_owned())
        );
        let too_long = json!({"_msgId": "m".repeat(257)})
            .as_object()
            .unwrap()
            .clone();
        assert_eq!(
            drain_command_id_for_payload(7, "c", "q", Some("instance"), &too_long),
            Some(drain_command_id(7, "c", "q", "instance"))
        );
    }
}
