//! Canonical internal turn-projection metadata keys (`_...`) shared across
//! `tofu-core-utils`, `tofu-front-host`, `tofu-core-rs`, and `tofu-server`.
//!
//! Centralizing these keys prevents spelling drift between camelCase and
//! snake_case internal fields across turn persistence, SSE stripping, and
//! replay recovery.

/// Internal message identifier key.
pub const MSG_ID: &str = "_msgId";
/// Marks synthetic/nonhuman virtual user turns.
pub const IS_VIRTUAL_USER: &str = "_isVirtualUser";
/// Canonical execution-identity map stored on conversation/turn metadata.
pub const CONVERSATION_EXECUTION_IDENTITY: &str = "_conversationExecutionIdentity";
/// Internal turn identity keys.
pub const TURN_ID: &str = "_turnId";
pub const ATTEMPT_ID: &str = "_attemptId";
pub const TASK_ID: &str = "_taskId";
/// Mid-turn steer & background-command injection lists.
pub const USER_STEER_INJECTS: &str = "_userSteerInjects";
pub const BG_COMMAND_INJECTS: &str = "_bgCommandInjects";
pub const INBOX_INJECTS: &str = "_inboxInjects";
pub const PEER_INJECTS: &str = "_peerInjects";
/// Swarm snapshot payload attached to parent assistant turns.
pub const SWARM_SNAPSHOT: &str = "_swarmSnapshot";
/// Project consultation marker on headless consultation turn contexts.
pub const PROJECT_CONSULTATION_V1: &str = "_projectConsultationV1";

/// Provider-private replay fields on `toolRounds` entries (both camelCase and
/// snake_case aliases) that must NEVER leak onto browser SSE or read projections.
pub const RESPONSES_ITEMS: &str = "_responsesItems";
pub const RESPONSES_ITEMS_SNAKE: &str = "_responses_items";
pub const ANTHROPIC_CONTENT_BLOCKS: &str = "_anthropicContentBlocks";
pub const ANTHROPIC_CONTENT_BLOCKS_SNAKE: &str = "_anthropic_content_blocks";
pub const THINKING_SIGNATURE: &str = "thinkingSignature";

/// Exact list of browser-private fields stripped from every `toolRounds` entry
/// across `tofu-core-utils::turn_projection` and `tofu-front-host::conversation_sse`.
pub const BROWSER_PRIVATE_TOOL_ROUND_FIELDS: [&str; 5] = [
    RESPONSES_ITEMS,
    RESPONSES_ITEMS_SNAKE,
    ANTHROPIC_CONTENT_BLOCKS,
    ANTHROPIC_CONTENT_BLOCKS_SNAKE,
    THINKING_SIGNATURE,
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_private_tool_round_fields_cover_both_camel_and_snake_provider_blobs() {
        assert!(BROWSER_PRIVATE_TOOL_ROUND_FIELDS.contains(&RESPONSES_ITEMS));
        assert!(BROWSER_PRIVATE_TOOL_ROUND_FIELDS.contains(&RESPONSES_ITEMS_SNAKE));
        assert!(BROWSER_PRIVATE_TOOL_ROUND_FIELDS.contains(&ANTHROPIC_CONTENT_BLOCKS));
        assert!(BROWSER_PRIVATE_TOOL_ROUND_FIELDS.contains(&ANTHROPIC_CONTENT_BLOCKS_SNAKE));
        assert!(BROWSER_PRIVATE_TOOL_ROUND_FIELDS.contains(&THINKING_SIGNATURE));
    }
}
