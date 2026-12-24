//! Provider/model capability boundaries verified from live provider responses.
//!
//! Single authority for models that a specific provider endpoint is statically
//! known never to serve, independent of whether the model exists in the
//! official catalog for other endpoints.
//!
//! NOTE: Codex ChatGPT-account (`oauth_codex` / `chatgpt.com/backend-api/codex`)
//! model availability is dynamic per account/plan and client version
//! (`GET /backend-api/codex/models?client_version=...` + `codex_models_cache.json`).
//! OpenAI enabled `gpt-6.3-astra`, `gpt-6.2-sol`, and `gpt-6.1-terra` directly on
//! ChatGPT Pro OAuth (`HTTP/2 200` on `POST /backend-api/codex/responses` with
//! `client_version=0.180.0`, verified 2026-12-24). Static model-name blacklisting
//! therefore stays empty (`&[]`); per-account accessibility is governed by the
//! live `/models` catalog and runtime HTTP 400 `model_not_in_accessible_catalog`
//! classification/failover in `resilience/classify.rs`, `provider_wire.rs`, and
//! `fallback.rs`.

/// Models statically excluded from the Codex ChatGPT-account endpoint
/// (`oauth_codex` / `chatgpt.com/backend-api/codex`).
///
/// Intentionally empty: Codex ChatGPT-account accessible catalogs evolve
/// dynamically per account/plan and are governed by live `/models` discovery
/// and runtime `model_not_in_accessible_catalog` failover rather than a
/// hardcoded model-name blacklist.
pub const CODEX_CHATGPT_ACCOUNT_UNSUPPORTED_MODELS: &[&str] = &[];

/// Normalize a wire/model ID to the bare model slug used for capability checks.
pub fn normalize_capability_model_id(model_id: &str) -> String {
    let trimmed = model_id.trim();
    let tail = trimmed.rsplit('/').next().unwrap_or(trimmed).trim();
    tail.to_ascii_lowercase()
}

/// Whether the Codex ChatGPT-account endpoint (`oauth_codex`) is statically
/// known to reject `model_id`.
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
    fn codex_chatgpt_account_boundary_delegates_to_live_catalog_not_static_blacklist() {
        for id in [
            "gpt-6.3-astra",
            "openai/gpt-6.3-astra",
            "models/gpt-6.3-astra",
            "GPT-6.3-ASTRA",
            "gpt-6.2-sol",
            "gpt-6.1-terra",
            "gpt-6-luna",
            "gpt-5.6-terra",
            "gpt-5.6-luna",
            "gpt-6-astra",
        ] {
            assert!(
                !is_codex_chatgpt_account_unsupported_model(id),
                "{id} must not be statically blacklisted on oauth_codex"
            );
            assert!(codex_chatgpt_account_supports_model(id));
        }
        assert!(is_codex_chatgpt_account_provider("oauth_codex"));
        assert!(is_codex_chatgpt_account_provider("OAuth_Codex"));
        assert!(!is_codex_chatgpt_account_provider("sub_credit_codex"));
        assert!(!is_codex_chatgpt_account_provider("openai"));
    }
}
