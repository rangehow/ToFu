//! Identity and scoped SQL read markers for a native Conversation Attempt.

pub const NATIVE_BOUNDS_SCOPE: &str = "_nativeConversationAttemptBounds";
pub const NATIVE_EVENTS_SCOPE: &str = "_nativeConversationAttemptEvents";
pub const NATIVE_ROUND_RECEIPTS_SCOPE: &str = "_nativeConversationAttemptRoundReceipts";
pub const NATIVE_WIRE_SCOPE: &str = "_nativeConversationWire";
pub const WIRE_SNAPSHOT_TYPES: [&str; 2] = ["messages_snapshot", "tool_wire_projection"];
pub const ROUND_ENTRY_TYPE: &str = "round_start";
pub const ROUND_RECEIPT_TYPES: [&str; 2] = [ROUND_ENTRY_TYPE, "round_usage"];

/// Extract the round number from a durable model round entry.
pub fn round_entry_number(event: &serde_json::Value) -> Option<u64> {
    if event["type"] != ROUND_ENTRY_TYPE {
        return None;
    }
    event["roundNum"].as_u64().filter(|round| *round > 0)
}

pub fn attempt_id(task_id: &str) -> Option<&str> {
    task_id
        .strip_prefix("conversation-attempt:")
        .filter(|id| !id.is_empty() && id.chars().count() <= 128)
}
