//! Conversation-turn attempt identity predicates, ported from
//! `lib/conversation_sync/attempt_identity.py`.
//!
//! Inline and virtual-user carrier tasks are transport holders, never turn
//! executors; a shallow-copied parent config must not let them overwrite the
//! authoritative turn. The Python callers keep their Mapping type checks and
//! pass only the extracted values here.

fn present(value: Option<&str>) -> bool {
    value.is_some_and(|value| !value.trim().is_empty())
}

/// `is_conversation_attempt` over already-extracted values.
pub fn is_conversation_attempt(
    turn_id: Option<&str>,
    attempt_id: Option<&str>,
    inline_messages: bool,
    virtual_user_subtask: bool,
) -> bool {
    !inline_messages && !virtual_user_subtask && present(turn_id) && present(attempt_id)
}

/// `persisted_result_is_conversation_attempt` over already-extracted values.
pub fn persisted_result_is_conversation_attempt(
    turn_id: Option<&str>,
    attempt_id: Option<&str>,
) -> bool {
    present(turn_id) && present(attempt_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_and_virtual_user_carriers_are_not_attempts() {
        assert!(is_conversation_attempt(Some("t"), Some("a"), false, false));
        assert!(!is_conversation_attempt(Some("t"), Some("a"), true, false));
        assert!(!is_conversation_attempt(Some("t"), Some("a"), false, true));
        assert!(!is_conversation_attempt(Some("t"), None, false, false));
        assert!(!is_conversation_attempt(Some(" "), Some("a"), false, false));
    }

    #[test]
    fn persisted_results_need_both_ids() {
        assert!(persisted_result_is_conversation_attempt(
            Some("t"),
            Some("a")
        ));
        assert!(!persisted_result_is_conversation_attempt(
            Some("t"),
            Some("")
        ));
        assert!(!persisted_result_is_conversation_attempt(None, Some("a")));
    }
}
