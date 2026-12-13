//! Normalize OpenAI Chat Completions request targets at the provider boundary.

/// Preserve exact complete endpoints. For a base prefix, insert the operation
/// path before the existing query or fragment and normalize the join slash.
pub fn openai_chat(base_url: &str) -> String {
    let boundary = base_url.find(['?', '#']).unwrap_or(base_url.len());
    let (path, suffix) = base_url.split_at(boundary);
    let prefix = path.trim_end_matches('/');
    if prefix.ends_with("/chat/completions") {
        base_url.to_owned()
    } else {
        format!("{prefix}/chat/completions{suffix}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn openai_chat_appends_endpoint_preserving_query_fragment_and_idempotence() {
        assert_eq!(
            openai_chat("https://api.openai.com/v1"),
            "https://api.openai.com/v1/chat/completions"
        );
        assert_eq!(
            openai_chat("https://api.openai.com/v1///"),
            "https://api.openai.com/v1/chat/completions"
        );
        assert_eq!(
            openai_chat("https://example.azure.com/openai/deployments/d1?api-version=2024-06-01"),
            "https://example.azure.com/openai/deployments/d1/chat/completions?api-version=2024-06-01"
        );
        assert_eq!(
            openai_chat("https://proxy.local/v1/#frag"),
            "https://proxy.local/v1/chat/completions#frag"
        );
        assert_eq!(
            openai_chat("https://api.openai.com/v1/chat/completions?api-version=1"),
            "https://api.openai.com/v1/chat/completions?api-version=1"
        );
    }
}
