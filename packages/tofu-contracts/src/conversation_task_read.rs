//! Identity and scoped SQL read markers for a native Conversation Attempt.

pub const NATIVE_BOUNDS_SCOPE: &str = "_nativeConversationAttemptBounds";
pub const NATIVE_EVENTS_SCOPE: &str = "_nativeConversationAttemptEvents";
pub const NATIVE_ROUND_RECEIPTS_SCOPE: &str = "_nativeConversationAttemptRoundReceipts";
pub const ROUND_RECEIPT_TYPES: [&str; 2] = ["round_start", "round_usage"];

pub fn attempt_id(task_id: &str) -> Option<&str> {
    task_id
        .strip_prefix("conversation-attempt:")
        .filter(|id| !id.is_empty() && id.chars().count() <= 128)
}
