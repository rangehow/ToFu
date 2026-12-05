//! Storage identity for paid Research protocol draft recovery records.

pub const NAMESPACE: &str = "research.protocol_draft.v1";
const REQUEST_PREFIX: &str = "research-draft-";

pub fn request_id(attempt: &str) -> Option<String> {
    if attempt.len() != 64
        || !attempt
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return None;
    }
    Some(format!("{REQUEST_PREFIX}{attempt}"))
}

pub fn owned_key(owner: u64, key: &str) -> bool {
    key.strip_prefix(&format!("{owner}:{REQUEST_PREFIX}"))
        .is_some_and(|attempt| request_id(attempt).is_some())
}
