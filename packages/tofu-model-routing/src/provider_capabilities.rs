//! Provider/model capability boundaries verified from live provider responses.
//!
//! Single authority for models that a specific provider endpoint is known not
//! to serve, independent of whether the model exists in the official catalog
//! for other endpoints. Lower-level catalog reconciliation, traversal, routing
//! and provider wire classifiers all consult this module instead of duplicating
//! model-name lists.

/// Models explicitly rejected by the Codex ChatGPT-account endpoint
/// (`oauth_codex` / `chatgpt.com/backend-api/codex`).
///
/// Live provider response (HTTP 400, verified 2026-12-21 from
/// `logs/server-console.log`):
///
/// ```json
/// {"detail":"The 'gpt-6.3-astra' model is not supported when using Codex with a ChatGPT account.",
///  "error":{"type":"invalid_request_error","code":"model_not_found",
///           "message":"The 'gpt-6.3-astra' model is not supported when using Codex with a ChatGPT account.",
///           "subreason":"model_not_in_accessible_catalog"}}
/// ```
///
/// The same response was observed for `gpt-6.2-sol` and `gpt-6.1-terra`, and
/// the live `codex_models_cache.json` accessible catalog does not list any of
/// them. They remain callable through OpenAI API-key routes (`openai` /
/// `sub_credit_codex`), so this list applies ONLY to the ChatGPT-account Codex
/// endpoint.
pub const CODEX_CHATGPT_ACCOUNT_UNSUPPORTED_MODELS: &[&str] =
    &["gpt-6.3-astra", "gpt-6.2-sol", "gpt-6.1-terra"];

/// Normalize a wire/model ID to the bare model slug used for capability checks.
pub fn normalize_capability_model_id(model_id: &str) -> String {
    let trimmed = model_id.trim();
    let tail = trimmed.rsplit('/').next().unwrap_or(trimmed).trim();
    tail.to_ascii_lowercase()
}

/// Whether the Codex ChatGPT-account endpoint (`oauth_codex`) is known to
/// reject `model_id` as not in its accessible catalog.
pub fn is_codex_chatgpt_account_unsupported_model(model_id: &str) -> bool {
    let normalized = normalize_capability_model_id(model_id);
    !normalized.is_empty()
        && CODEX_CHATGPT_ACCOUNT_UNSUPPORTED_MODELS
            .iter()
            .any(|unsupported| *unsupported == normalized)
}

/// Complement of [`is_codex_chatgpt_account_unsupported_model`].
pub fn codex_chatgpt_account_supports_model(model_id: &str) -> bool {
    !is_codex_chatgpt_account_unsupported_model(model_id)
}

/// Whether `provider_id` is the ChatGPT-account Codex OAuth provider.
pub fn is_codex_chatgpt_account_provider(provider_id: &str) -> bool {
    provider_id.trim().eq_ignore_ascii_case("oauth_codex")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_chatgpt_account_boundary_matches_prefixed_and_bare_wires() {
        for id in [
            "gpt-6.3-astra",
            "openai/gpt-6.3-astra",
            "models/gpt-6.3-astra",
            "GPT-6.3-ASTRA",
            "gpt-6.2-sol",
            "gpt-6.1-terra",
        ] {
            assert!(
                is_codex_chatgpt_account_unsupported_model(id),
                "{id} must be rejected on oauth_codex"
            );
            assert!(!codex_chatgpt_account_supports_model(id));
        }
        for id in [
            "gpt-6-luna",
            "gpt-5.6-terra",
            "gpt-5.6-luna",
            "gpt-6.3-astra-healthcare",
            "gpt-6-astra",
        ] {
            assert!(
                codex_chatgpt_account_supports_model(id),
                "{id} is not in the observed unsupported boundary"
            );
        }
        assert!(is_codex_chatgpt_account_provider("oauth_codex"));
        assert!(is_codex_chatgpt_account_provider("OAuth_Codex"));
        assert!(!is_codex_chatgpt_account_provider("sub_credit_codex"));
        assert!(!is_codex_chatgpt_account_provider("openai"));
    }
}
