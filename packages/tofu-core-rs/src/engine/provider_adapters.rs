//! Vendor-specific OpenAI-compatible, Gemini, and local-serve provider adapters.
//!
//! Normalizes base URLs, default headers, keyless local authentication, and
//! OAuth bearer headers across OpenAI, Anthropic, Google Gemini, DeepSeek,
//! OpenRouter, Kimi/Moonshot, MiniMax, Qwen/DashScope, GLM/Zhipu, Doubao,
//! Groq, Mistral, xAI, and local model servers (Ollama / vLLM / llama.cpp /
//! LM Studio) without altering any existing golden wire bytes.

#![forbid(unsafe_code)]

use crate::wire::{Protocol, SealedRequest};

/// Recognized upstream model provider vendor families.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProviderVendor {
    OpenAi,
    Anthropic,
    Gemini,
    DeepSeek,
    OpenRouter,
    Kimi,
    MiniMax,
    Qwen,
    Glm,
    Doubao,
    Groq,
    Mistral,
    Xai,
    LocalServe,
    GenericOpenAiCompat,
}

impl ProviderVendor {
    /// Detect the provider vendor from `provider_id`, `base_url`, and `model`.
    pub fn detect(provider_id: &str, base_url: &str, model: &str) -> Self {
        let pid = provider_id.trim().to_ascii_lowercase();
        let url = base_url.trim().to_ascii_lowercase();
        let m = model.trim().to_ascii_lowercase();

        if pid.contains("gemini")
            || pid == "google"
            || url.contains("generativelanguage.googleapis.com")
            || url.contains("aiplatform.googleapis.com")
            || (pid.is_empty() && m.starts_with("gemini"))
        {
            return Self::Gemini;
        }
        if pid.contains("anthropic")
            || pid == "claude"
            || pid == "oauth_claude"
            || pid.contains("claude")
            || url.contains("api.anthropic.com")
        {
            return Self::Anthropic;
        }
        if pid.contains("deepseek") || url.contains("api.deepseek.com") || m.starts_with("deepseek")
        {
            return Self::DeepSeek;
        }
        if pid.contains("openrouter") || url.contains("openrouter.ai") {
            return Self::OpenRouter;
        }
        if pid.contains("kimi")
            || pid.contains("moonshot")
            || url.contains("api.moonshot.cn")
            || url.contains("api.kimi.com")
            || m.starts_with("kimi")
            || m.starts_with("moonshot")
        {
            return Self::Kimi;
        }
        if pid.contains("minimax")
            || url.contains("api.minimax")
            || url.contains("api.minimaxi")
            || m.contains("minimax")
        {
            return Self::MiniMax;
        }
        if pid.contains("qwen")
            || pid.contains("dashscope")
            || pid.contains("aliyun")
            || url.contains("dashscope.aliyuncs.com")
            || m.starts_with("qwen")
        {
            return Self::Qwen;
        }
        if pid.contains("glm")
            || pid.contains("zhipu")
            || url.contains("open.bigmodel.cn")
            || m.starts_with("glm-")
        {
            return Self::Glm;
        }
        if pid.contains("doubao")
            || pid.contains("volcengine")
            || url.contains("ark.cn-beijing.volces.com")
            || m.contains("doubao")
        {
            return Self::Doubao;
        }
        if pid.contains("groq") || url.contains("api.groq.com") {
            return Self::Groq;
        }
        if pid.contains("mistral") || url.contains("api.mistral.ai") {
            return Self::Mistral;
        }
        if pid == "xai" || url.contains("api.x.ai") || m.starts_with("grok") {
            return Self::Xai;
        }
        if pid.contains("local")
            || pid.contains("ollama")
            || pid.contains("vllm")
            || pid.contains("lmstudio")
            || pid.contains("llamacpp")
            || is_loopback_local_serve(&url)
        {
            return Self::LocalServe;
        }
        if pid == "openai"
            || pid == "codex"
            || pid == "oauth_codex"
            || pid.contains("codex")
            || url.contains("api.openai.com")
            || url.contains("chatgpt.com/backend-api/codex")
        {
            return Self::OpenAi;
        }
        Self::GenericOpenAiCompat
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::Anthropic => "anthropic",
            Self::Gemini => "gemini",
            Self::DeepSeek => "deepseek",
            Self::OpenRouter => "openrouter",
            Self::Kimi => "kimi",
            Self::MiniMax => "minimax",
            Self::Qwen => "qwen",
            Self::Glm => "glm",
            Self::Doubao => "doubao",
            Self::Groq => "groq",
            Self::Mistral => "mistral",
            Self::Xai => "xai",
            Self::LocalServe => "local_serve",
            Self::GenericOpenAiCompat => "openai_compat",
        }
    }

    /// Whether this vendor permits keyless local requests (e.g. Ollama / vLLM / llama.cpp).
    pub fn allows_empty_api_key(self) -> bool {
        matches!(self, Self::LocalServe)
    }

    /// Normalize vendor base URLs when callers provide bare host origins.
    pub fn normalize_base_url(self, base_url: &str) -> String {
        let trimmed = base_url.trim().trim_end_matches('/');
        if trimmed.is_empty() {
            return String::new();
        }
        match self {
            Self::Qwen if trimmed == "https://dashscope.aliyuncs.com" => {
                "https://dashscope.aliyuncs.com/compatible-mode/v1".to_owned()
            }
            Self::OpenRouter if trimmed == "https://openrouter.ai" => {
                "https://openrouter.ai/api/v1".to_owned()
            }
            Self::DeepSeek if trimmed == "https://api.deepseek.com" => {
                "https://api.deepseek.com/v1".to_owned()
            }
            Self::Gemini if trimmed == "https://generativelanguage.googleapis.com" => {
                "https://generativelanguage.googleapis.com/v1beta".to_owned()
            }
            _ => trimmed.to_owned(),
        }
    }

    /// Default vendor attribution/compatibility headers (only applied when not
    /// already present on the request).
    pub fn default_headers(self) -> &'static [(&'static str, &'static str)] {
        match self {
            Self::OpenRouter => &[("HTTP-Referer", "https://tofu.local"), ("X-Title", "Tofu")],
            Self::Kimi => &[("X-Msh-Platform", "tofu"), ("User-Agent", "Tofu/1.0")],
            _ => &[],
        }
    }
}

fn is_loopback_local_serve(url_lower: &str) -> bool {
    let rest = url_lower
        .strip_prefix("http://")
        .or_else(|| url_lower.strip_prefix("https://"))
        .unwrap_or("");
    // Local model server conventional ports (Ollama 11434, vLLM 8000, LM Studio 1234, llama.cpp 8080)
    rest.starts_with("127.0.0.1:11434")
        || rest.starts_with("localhost:11434")
        || rest.starts_with("127.0.0.1:1234")
        || rest.starts_with("localhost:1234")
        || rest.starts_with("127.0.0.1:8000")
        || rest.starts_with("localhost:8000")
}

/// Apply vendor default headers, OAuth bearer shaping, and keyless local-serve
/// cleanup onto a [`SealedRequest`] produced by [`crate::wire::prepare`].
pub fn apply_vendor_adaptations(
    sealed: &mut SealedRequest,
    protocol: Protocol,
    vendor: ProviderVendor,
    keyless_local: bool,
    oauth_bearer_token: Option<&str>,
) {
    // 1. Apply vendor default headers without overriding explicit route headers.
    for &(name, value) in vendor.default_headers() {
        if !sealed
            .headers
            .iter()
            .any(|(existing, _)| existing.eq_ignore_ascii_case(name))
        {
            sealed.headers.push((name.to_owned(), value.to_owned()));
        }
    }

    // 2. OAuth bearer shaping: ensure `Authorization: Bearer <token>` and avoid
    //    sending API-key-only headers (`x-api-key`, `x-goog-api-key`) with an OAuth token.
    if let Some(token) = oauth_bearer_token.filter(|t| !t.is_empty()) {
        if matches!(protocol, Protocol::Gemini | Protocol::Anthropic) {
            sealed.headers.retain(|(name, _)| {
                !name.eq_ignore_ascii_case("x-goog-api-key")
                    && !name.eq_ignore_ascii_case("x-api-key")
            });
        }
        let bearer = format!("Bearer {token}");
        if let Some(slot) = sealed
            .headers
            .iter_mut()
            .find(|(name, _)| name.eq_ignore_ascii_case("authorization"))
        {
            slot.1 = bearer;
        } else {
            sealed.headers.push(("Authorization".to_owned(), bearer));
        }
        return;
    }

    // 3. Keyless local-serve routes (Ollama / vLLM / local_identity with empty key):
    //    strip empty `Authorization: Bearer ` header cleanly.
    if keyless_local || vendor.allows_empty_api_key() {
        sealed.headers.retain(|(name, val)| {
            !(name.eq_ignore_ascii_case("authorization") && val.trim() == "Bearer")
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vendor_detection_identifies_all_major_providers_and_local_serve() {
        assert_eq!(
            ProviderVendor::detect("deepseek", "https://api.deepseek.com/v1", "deepseek-chat"),
            ProviderVendor::DeepSeek
        );
        assert_eq!(
            ProviderVendor::detect("openrouter", "https://openrouter.ai/api/v1", "qwen/qwen3"),
            ProviderVendor::OpenRouter
        );
        assert_eq!(
            ProviderVendor::detect(
                "google",
                "https://generativelanguage.googleapis.com/v1beta",
                "gemini-2.5-pro"
            ),
            ProviderVendor::Gemini
        );
        assert_eq!(
            ProviderVendor::detect("kimi", "https://api.kimi.com/coding/v1", "kimi-k2"),
            ProviderVendor::Kimi
        );
        assert_eq!(
            ProviderVendor::detect("minimax", "https://api.minimax.chat/v1", "MiniMax-M2.5"),
            ProviderVendor::MiniMax
        );
        assert_eq!(
            ProviderVendor::detect("dashscope", "https://dashscope.aliyuncs.com", "qwen3-max"),
            ProviderVendor::Qwen
        );
        assert_eq!(
            ProviderVendor::detect("ollama", "http://127.0.0.1:11434/v1", "llama3.3"),
            ProviderVendor::LocalServe
        );
        assert_eq!(
            ProviderVendor::detect(
                "oauth_codex",
                "https://chatgpt.com/backend-api/codex",
                "gpt-6.2-sol"
            ),
            ProviderVendor::OpenAi
        );
        assert_eq!(
            ProviderVendor::detect("", "https://chatgpt.com/backend-api/codex", "gpt-6.2-sol"),
            ProviderVendor::OpenAi
        );
        assert_eq!(
            ProviderVendor::detect(
                "oauth_claude",
                "https://api.anthropic.com/v1",
                "claude-opus-5"
            ),
            ProviderVendor::Anthropic
        );
        assert_eq!(
            ProviderVendor::detect("oauth_kimi", "https://api.kimi.com/coding/v1", "kimi-k2"),
            ProviderVendor::Kimi
        );
        assert_eq!(
            ProviderVendor::Qwen.normalize_base_url("https://dashscope.aliyuncs.com"),
            "https://dashscope.aliyuncs.com/compatible-mode/v1"
        );
    }

    #[test]
    fn vendor_adaptations_apply_openrouter_headers_oauth_bearer_and_strip_empty_local_auth() {
        let mut req = SealedRequest {
            url: "https://openrouter.ai/api/v1/chat/completions".into(),
            headers: vec![
                ("Content-Type".into(), "application/json".into()),
                ("Authorization".into(), "Bearer ".into()),
            ],
            payload: b"{}".to_vec(),
            tool_names: vec![],
        };
        apply_vendor_adaptations(
            &mut req,
            Protocol::OpenAi,
            ProviderVendor::LocalServe,
            true,
            None,
        );
        assert!(!req
            .headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("authorization")));

        apply_vendor_adaptations(
            &mut req,
            Protocol::Gemini,
            ProviderVendor::OpenRouter,
            false,
            Some("ya29.oauth-token"),
        );
        assert!(req
            .headers
            .iter()
            .any(|(k, v)| k == "X-Title" && v == "Tofu"));
        assert!(req
            .headers
            .iter()
            .any(|(k, v)| k == "Authorization" && v == "Bearer ya29.oauth-token"));
    }
}
