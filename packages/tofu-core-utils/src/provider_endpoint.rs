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
