//! Identity and scoped SQL read marker for a native Conversation Attempt.

pub const NATIVE_BOUNDS_SCOPE: &str = "_nativeConversationAttemptBounds";

pub fn attempt_id(task_id: &str) -> Option<&str> {
    task_id
        .strip_prefix("conversation-attempt:")
        .filter(|id| !id.is_empty() && id.chars().count() <= 128)
}
