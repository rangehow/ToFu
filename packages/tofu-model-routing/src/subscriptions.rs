//! Unified subscription, access-channel, companion API-credit, and routing semantics.
//!
//! Single Rust authority for:
//! - Canonical subscription identity & alias convergence (`kimi_code` -> `kimi`,
//!   `oauth_codex` -> `codex`, `sub_credit_<id>` -> `<id>`).
//! - Companion API credit (API 增金) presets for every subscription, with optional
//!   custom Base URL overrides for regional/international endpoints.
//! - Unified provider role classification and consumption-priority ranking:
//!   subscription primary quota (tier 0) -> companion API credit overflow (tier 1)
//!   -> standalone pay-as-you-go providers (tier 2), while respecting explicit owner
//!   priority and live health/quota gates.

use std::collections::BTreeSet;

/// Deterministic prefix for a subscription's linked companion API credit provider.
pub const COMPANION_CREDIT_PREFIX: &str = "sub_credit_";

/// OAuth-managed provider prefix in model-routing v2.
pub const OAUTH_PROVIDER_PREFIX: &str = "oauth_";

/// Built-in OAuth/CLI subscription identifiers.
pub const OAUTH_SUBSCRIPTIONS: &[&str] = &["codex", "claude", "kimi", "antigravity"];

/// Supported `subscription_accounts[].method` values.
pub const ACCOUNT_METHODS: &[&str] = &["browser", "device", "api_key", "local_cli", "api_credit"];

/// Provider role in the unified subscription + provider model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderRole {
    /// Primary subscription quota (OAuth or coding-plan key).
    SubscriptionPrimary,
    /// Companion API credit attached to a subscription (`sub_credit_<id>`).
    SubscriptionApiCredit,
    /// Standalone BYO, relay, or local provider.
    Standalone,
}

impl ProviderRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SubscriptionPrimary => "subscription_primary",
            Self::SubscriptionApiCredit => "subscription_api_credit",
            Self::Standalone => "standalone",
        }
    }
}

/// Official companion API credit preset for one subscription.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompanionApiPreset {
    pub subscription_id: String,
    pub provider_id: String,
    pub label: String,
    pub default_base_url: String,
    /// Model-routing v2 wire protocol (`openai_chat`, `anthropic_messages`, ...).
    pub protocol: String,
    /// Discovery client protocol (`openai`, `anthropic`).
    pub discovery_protocol: String,
    /// Optional provider template key used to hydrate official model capability facts.
    pub template_key: String,
    pub key_console_url: String,
    pub requires_custom_base_url: bool,
}

/// Canonical subscription id for an account namespace, template alias, or provider id.
///
/// Unifies duplicate product identities without breaking legacy callers:
/// - `oauth_codex` -> `codex`
/// - `oauth_claude` -> `claude`
/// - `oauth_kimi` -> `kimi`
/// - `kimi_code` -> `kimi`
/// - `sub_credit_<id>` -> `<id>`
pub fn canonical_subscription_id(value: &str) -> String {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Some(rest) = trimmed.strip_prefix(COMPANION_CREDIT_PREFIX) {
        return canonical_subscription_id(rest);
    }
    match trimmed {
        "oauth_codex" => "codex".to_owned(),
        "oauth_claude" => "claude".to_owned(),
        "oauth_kimi" | "kimi_code" => "kimi".to_owned(),
        other => other.to_owned(),
    }
}

/// True when `template_key` is a plan-key template folded into an account subscription.
pub fn is_folded_plan_template(template_key: &str) -> bool {
    template_key.trim() == "kimi_code"
}

/// Deterministic model-routing v2 provider id for a subscription's companion API credit.
pub fn companion_credit_provider_id(subscription_id: &str) -> String {
    let canonical = canonical_subscription_id(subscription_id);
    if canonical.is_empty() {
        return String::new();
    }
    format!("{COMPANION_CREDIT_PREFIX}{canonical}")
}

/// Extract the owning canonical subscription id if `provider_id` is a companion API credit provider.
pub fn subscription_id_from_credit_provider(provider_id: &str) -> Option<String> {
    let rest = provider_id.trim().strip_prefix(COMPANION_CREDIT_PREFIX)?;
    let canonical = canonical_subscription_id(rest);
    if canonical.is_empty() {
        None
    } else {
        Some(canonical)
    }
}

/// Primary model-routing v2 provider id for a subscription when one exists.
pub fn primary_provider_id_for_subscription(subscription_id: &str) -> Option<String> {
    match canonical_subscription_id(subscription_id).as_str() {
        "" | "antigravity" => None,
        "codex" => Some("oauth_codex".to_owned()),
        "claude" => Some("oauth_claude".to_owned()),
        "kimi" => Some("oauth_kimi".to_owned()),
        plan_id => Some(plan_id.to_owned()),
    }
}

/// Classify any model-routing v2 `provider_id` into `(role, owning_subscription_id)`.
pub fn classify_provider(
    provider_id: &str,
    plan_subscription_ids: &BTreeSet<String>,
) -> (ProviderRole, Option<String>) {
    let trimmed = provider_id.trim();
    if trimmed.is_empty() {
        return (ProviderRole::Standalone, None);
    }
    if let Some(sub_id) = subscription_id_from_credit_provider(trimmed) {
        return (ProviderRole::SubscriptionApiCredit, Some(sub_id));
    }
    if matches!(trimmed, "oauth_codex" | "oauth_claude" | "oauth_kimi") {
        return (
            ProviderRole::SubscriptionPrimary,
            Some(canonical_subscription_id(trimmed)),
        );
    }
    if trimmed == "kimi_code" || plan_subscription_ids.contains(trimmed) {
        return (
            ProviderRole::SubscriptionPrimary,
            Some(canonical_subscription_id(trimmed)),
        );
    }
    (ProviderRole::Standalone, None)
}

/// Return the official companion API credit preset for any subscription.
///
/// Every subscription supports attaching a companion API credit; subscriptions with
/// known official API endpoints pre-fill the Base URL, protocol, and model-hydration
/// template key, while unknown/custom subscriptions accept an explicit custom Base URL.
pub fn companion_api_preset(subscription_id: &str) -> CompanionApiPreset {
    let canonical = canonical_subscription_id(subscription_id);
    let provider_id = companion_credit_provider_id(&canonical);
    let (label, default_base_url, protocol, discovery_protocol, template_key, key_console_url) =
        match canonical.as_str() {
            "codex" => (
                "OpenAI API",
                "https://api.openai.com/v1",
                "openai_chat",
                "openai",
                "openai",
                "https://platform.openai.com/api-keys",
            ),
            "claude" => (
                "Anthropic API",
                "https://api.anthropic.com/v1",
                "anthropic_messages",
                "anthropic",
                "",
                "https://console.anthropic.com/settings/keys",
            ),
            "kimi" => (
                "Moonshot API",
                "https://api.moonshot.cn/v1",
                "openai_chat",
                "openai",
                "kimi",
                "https://platform.moonshot.cn/console/api-keys",
            ),
            "antigravity" => (
                "Google Gemini API",
                "https://generativelanguage.googleapis.com/v1beta/openai",
                "openai_chat",
                "openai",
                "gemini",
                "https://aistudio.google.com/apikey",
            ),
            "ark_coding_plan" => (
                "Volcengine Ark API",
                "https://ark.cn-beijing.volces.com/api/v3",
                "openai_chat",
                "openai",
                "doubao",
                "https://console.volcengine.com/ark/region:ark+cn-beijing/apiKey",
            ),
            "bailian_coding_plan" | "bailian_token_plan" => (
                "Alibaba DashScope API",
                "https://dashscope.aliyuncs.com/compatible-mode/v1",
                "openai_chat",
                "openai",
                "qwen",
                "https://bailian.console.aliyun.com/?apiKey=1",
            ),
            "tencent_coding_plan" => (
                "Tencent Cloud API",
                "https://api.lkeap.cloud.tencent.com/v1",
                "openai_chat",
                "openai",
                "",
                "https://console.cloud.tencent.com/lkeap/api",
            ),
            "minimax_mplan" => (
                "MiniMax API",
                "https://api.minimax.cn/v1",
                "openai_chat",
                "openai",
                "",
                "https://platform.minimaxi.com/user-center/basic-information/interface-key",
            ),
            "opencode_go" => (
                "OpenCode Zen API",
                "https://opencode.ai/zen/v1",
                "openai_chat",
                "openai",
                "",
                "https://opencode.ai/auth",
            ),
            "command_code" => (
                "Command Code API",
                "https://api.commandcode.ai/provider/v1",
                "openai_chat",
                "openai",
                "command_code",
                "https://commandcode.ai/settings/keys",
            ),
            "opendesign" => (
                "Open Design API",
                "https://amr-link.open-design.ai/v1",
                "openai_chat",
                "openai",
                "opendesign",
                "https://open-design.ai/cloud/api-keys",
            ),
            _ => ("API", "", "openai_chat", "openai", "", ""),
        };

    CompanionApiPreset {
        subscription_id: canonical,
        provider_id,
        label: label.to_owned(),
        default_base_url: default_base_url.to_owned(),
        protocol: protocol.to_owned(),
        discovery_protocol: discovery_protocol.to_owned(),
        template_key: template_key.to_owned(),
        key_console_url: key_console_url.to_owned(),
        requires_custom_base_url: default_base_url.is_empty(),
    }
}

/// Resolve and syntactically validate the companion API base URL (preset or owner override).
///
/// Network/DNS SSRF checks remain enforced by the shared use-time egress guard.
pub fn resolve_companion_base_url(
    subscription_id: &str,
    custom_base_url: Option<&str>,
) -> Result<String, &'static str> {
    let preset = companion_api_preset(subscription_id);
    let candidate = custom_base_url
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(preset.default_base_url.as_str());
    if candidate.is_empty() {
        return Err("base_url_required");
    }
    if candidate.len() > 2048 || candidate.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err("base_url_invalid");
    }
    let lowered = candidate.to_ascii_lowercase();
    if !(lowered.starts_with("https://") || lowered.starts_with("http://")) {
        return Err("base_url_scheme_invalid");
    }
    let after_scheme = candidate
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or("");
    let authority = after_scheme.split('/').next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return Err("base_url_invalid");
    }
    Ok(candidate.trim_end_matches('/').to_owned())
}

/// Account default-selection channel scope: primary accounts and companion API credit
/// accounts maintain independent defaults so enabling an API credit never unsets the
/// default OAuth or plan-key account.
pub fn account_default_scope(method: &str) -> &'static str {
    if method.trim() == "api_credit" {
        "api_credit"
    } else {
        "primary"
    }
}

/// True when `method` is a valid persisted `subscription_accounts` method.
pub fn is_valid_account_method(method: &str) -> bool {
    ACCOUNT_METHODS.contains(&method.trim())
}

/// Routing preference rank given an optional preferred provider id.
///
/// - `0`: unpinned, or exact match with `preferred_provider_id`
/// - `1`: companion API credit belonging to the pinned subscription (overflow stays
///   within that subscription before spilling to unrelated providers)
/// - `2`: any other provider
pub fn preferred_provider_rank(
    provider_id: &str,
    preferred_provider_id: &str,
    plan_subscription_ids: &BTreeSet<String>,
) -> u8 {
    let preferred = preferred_provider_id.trim();
    if preferred.is_empty() || provider_id == preferred {
        return 0;
    }
    let (preferred_role, preferred_sub) = classify_provider(preferred, plan_subscription_ids);
    let (candidate_role, candidate_sub) = classify_provider(provider_id, plan_subscription_ids);
    if preferred_role == ProviderRole::SubscriptionPrimary
        && candidate_role == ProviderRole::SubscriptionApiCredit
        && preferred_sub.is_some()
        && preferred_sub == candidate_sub
    {
        return 1;
    }
    2
}

/// Channel consumption tier for automatic routing when offering priority & health tie.
///
/// - `0`: Primary subscription quota (`oauth_*` or coding-plan key)
/// - `1`: Companion API credit attached to a subscription (`sub_credit_*`)
/// - `2`: Standalone pay-as-you-go provider
///
/// Explicit owner `offering.priority` and live `health_penalty` remain ahead of this
/// tie-breaker, so degraded or exhausted subscription primary routes automatically spill
/// over to companion API credits before paid standalone providers.
pub fn channel_tier(provider_id: &str, plan_subscription_ids: &BTreeSet<String>) -> u8 {
    match classify_provider(provider_id, plan_subscription_ids).0 {
        ProviderRole::SubscriptionPrimary => 0,
        ProviderRole::SubscriptionApiCredit => 1,
        ProviderRole::Standalone => 2,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plans() -> BTreeSet<String> {
        BTreeSet::from([
            "opencode_go".to_owned(),
            "bailian_coding_plan".to_owned(),
            "ark_coding_plan".to_owned(),
        ])
    }

    #[test]
    fn canonical_identity_unifies_kimi_oauth_and_credit_prefixes() {
        assert_eq!(canonical_subscription_id("oauth_codex"), "codex");
        assert_eq!(canonical_subscription_id("oauth_claude"), "claude");
        assert_eq!(canonical_subscription_id("oauth_kimi"), "kimi");
        assert_eq!(canonical_subscription_id("kimi_code"), "kimi");
        assert_eq!(canonical_subscription_id("sub_credit_codex"), "codex");
        assert_eq!(canonical_subscription_id("sub_credit_kimi_code"), "kimi");
        assert_eq!(companion_credit_provider_id("kimi_code"), "sub_credit_kimi");
        assert!(is_folded_plan_template("kimi_code"));
        assert!(!is_folded_plan_template("opencode_go"));
    }

    #[test]
    fn every_builtin_subscription_has_companion_preset_and_custom_fallback() {
        let codex = companion_api_preset("codex");
        assert_eq!(codex.provider_id, "sub_credit_codex");
        assert_eq!(codex.default_base_url, "https://api.openai.com/v1");
        assert_eq!(codex.template_key, "openai");
        assert!(!codex.requires_custom_base_url);

        let claude = companion_api_preset("claude");
        assert_eq!(claude.protocol, "anthropic_messages");
        assert_eq!(claude.discovery_protocol, "anthropic");

        let antigravity = companion_api_preset("antigravity");
        assert_eq!(antigravity.template_key, "gemini");
        assert_eq!(
            antigravity.default_base_url,
            "https://generativelanguage.googleapis.com/v1beta/openai"
        );

        let custom = companion_api_preset("future_plan");
        assert_eq!(custom.provider_id, "sub_credit_future_plan");
        assert!(custom.requires_custom_base_url);
        assert_eq!(
            resolve_companion_base_url("future_plan", None),
            Err("base_url_required")
        );
        assert_eq!(
            resolve_companion_base_url("future_plan", Some("https://api.future.test/v1/")),
            Ok("https://api.future.test/v1".to_owned())
        );
    }

    #[test]
    fn base_url_override_rejects_bad_schemes_and_userinfo() {
        assert_eq!(
            resolve_companion_base_url("codex", None),
            Ok("https://api.openai.com/v1".to_owned())
        );
        assert_eq!(
            resolve_companion_base_url(
                "bailian_coding_plan",
                Some("https://dashscope-intl.aliyuncs.com/compatible-mode/v1/")
            ),
            Ok("https://dashscope-intl.aliyuncs.com/compatible-mode/v1".to_owned())
        );
        assert_eq!(
            resolve_companion_base_url("codex", Some("file:///etc/passwd")),
            Err("base_url_scheme_invalid")
        );
        assert_eq!(
            resolve_companion_base_url("codex", Some("https://user:pass@api.openai.com/v1")),
            Err("base_url_invalid")
        );
    }

    #[test]
    fn routing_prefers_subscription_primary_then_companion_credit_then_standalone() {
        let p = plans();
        assert_eq!(channel_tier("oauth_codex", &p), 0);
        assert_eq!(channel_tier("opencode_go", &p), 0);
        assert_eq!(channel_tier("sub_credit_codex", &p), 1);
        assert_eq!(channel_tier("sub_credit_opencode_go", &p), 1);
        assert_eq!(channel_tier("sub_credit_antigravity", &p), 1);
        assert_eq!(channel_tier("openrouter", &p), 2);
        assert_eq!(channel_tier("byo-openai-1234", &p), 2);
    }

    #[test]
    fn pinned_subscription_overflows_to_its_own_companion_credit_first() {
        let p = plans();
        assert_eq!(preferred_provider_rank("oauth_codex", "oauth_codex", &p), 0);
        assert_eq!(
            preferred_provider_rank("sub_credit_codex", "oauth_codex", &p),
            1
        );
        assert_eq!(
            preferred_provider_rank("sub_credit_claude", "oauth_codex", &p),
            2
        );
        assert_eq!(preferred_provider_rank("openrouter", "oauth_codex", &p), 2);

        assert_eq!(preferred_provider_rank("opencode_go", "opencode_go", &p), 0);
        assert_eq!(
            preferred_provider_rank("sub_credit_opencode_go", "opencode_go", &p),
            1
        );
        assert_eq!(preferred_provider_rank("openrouter", "", &p), 0);
    }

    #[test]
    fn default_scopes_separate_primary_and_api_credit() {
        assert_eq!(account_default_scope("browser"), "primary");
        assert_eq!(account_default_scope("device"), "primary");
        assert_eq!(account_default_scope("api_key"), "primary");
        assert_eq!(account_default_scope("local_cli"), "primary");
        assert_eq!(account_default_scope("api_credit"), "api_credit");
    }
}
