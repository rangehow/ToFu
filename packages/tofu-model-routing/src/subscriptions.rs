//! Unified subscription, access-channel, companion API-credit, routing, and
//! account/tier normalization semantics.
//!
//! Single Rust authority for:
//! - Canonical subscription identity & alias convergence (`kimi_code` -> `kimi`,
//!   `oauth_codex` -> `codex`, `sub_credit_<id>` -> `<id>`).
//! - Companion API credit presets for every subscription, with optional custom
//!   Base URL overrides for regional/international endpoints.
//! - Unified provider role classification and consumption-priority ranking.
//! - Private `subscription_accounts` and `subscription_tiers` aggregate normalization.

use std::collections::BTreeSet;
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::error::RoutingError;
use crate::json_util::{as_finite_f64, as_plain_object, py_is_printable};

/// Deterministic prefix for a subscription's linked companion API credit provider.
pub const COMPANION_CREDIT_PREFIX: &str = "sub_credit_";

/// OAuth-managed provider prefix in model-routing v2.
pub const OAUTH_PROVIDER_PREFIX: &str = "oauth_";

/// Local CLI external-runtime provider prefix in model-routing v2.
pub const LOCAL_CLI_PROVIDER_PREFIX: &str = "local_cli:";

pub fn is_local_cli_provider(provider_id: &str) -> bool {
    provider_id.trim().starts_with(LOCAL_CLI_PROVIDER_PREFIX)
}

pub fn local_cli_subscription_id(provider_id: &str) -> Option<&str> {
    provider_id
        .trim()
        .strip_prefix(LOCAL_CLI_PROVIDER_PREFIX)
        .filter(|s| !s.is_empty())
}

/// Built-in OAuth/CLI subscription identifiers.
pub const OAUTH_SUBSCRIPTIONS: &[&str] = &["codex", "claude", "kimi", "antigravity"];

/// Supported `subscription_accounts[].method` values.
pub const ACCOUNT_METHODS: &[&str] = &["browser", "device", "api_key", "local_cli", "api_credit"];

pub const ACCOUNT_FIELD: &str = "subscription_accounts";
pub const TIER_FIELD: &str = "subscription_tiers";
pub const MAX_EXPIRY_TIMESTAMP: f64 = 32_503_680_000.0;

/// Known built-in coding-plan subscription ids (non-OAuth presets + `kimi_code`).
pub const KNOWN_PLAN_SUBSCRIPTION_IDS: &[&str] = &[
    "ark_coding_plan",
    "bailian_coding_plan",
    "bailian_token_plan",
    "baidu_token_plan",
    "glm_coding_plan",
    "tencent_coding_plan",
    "minimax_mplan",
    "opencode_go",
    "command_code",
    "opendesign",
    "kimi_code",
];

pub fn known_plan_subscription_ids() -> BTreeSet<String> {
    KNOWN_PLAN_SUBSCRIPTION_IDS
        .iter()
        .map(|s| (*s).to_owned())
        .collect()
}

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
    pub protocol: String,
    pub discovery_protocol: String,
    pub template_key: String,
    pub key_console_url: String,
    pub requires_custom_base_url: bool,
}

impl CompanionApiPreset {
    pub fn to_json(&self) -> Value {
        json!({
            "subscription_id": self.subscription_id,
            "provider_id": self.provider_id,
            "label": self.label,
            "default_base_url": self.default_base_url,
            "protocol": self.protocol,
            "discovery_protocol": self.discovery_protocol,
            "template_key": self.template_key,
            "key_console_url": self.key_console_url,
            "requires_custom_base_url": self.requires_custom_base_url,
        })
    }
}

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

pub fn is_folded_plan_template(template_key: &str) -> bool {
    template_key.trim() == "kimi_code"
}

pub fn companion_credit_provider_id(subscription_id: &str) -> String {
    let canonical = canonical_subscription_id(subscription_id);
    if canonical.is_empty() {
        return String::new();
    }
    format!("{COMPANION_CREDIT_PREFIX}{canonical}")
}

pub fn subscription_id_from_credit_provider(provider_id: &str) -> Option<String> {
    let rest = provider_id.trim().strip_prefix(COMPANION_CREDIT_PREFIX)?;
    let canonical = canonical_subscription_id(rest);
    if canonical.is_empty() {
        None
    } else {
        Some(canonical)
    }
}

pub fn primary_provider_id_for_subscription(subscription_id: &str) -> Option<String> {
    match canonical_subscription_id(subscription_id).as_str() {
        "" | "antigravity" => None,
        "codex" => Some("oauth_codex".to_owned()),
        "claude" => Some("oauth_claude".to_owned()),
        "kimi" => Some("oauth_kimi".to_owned()),
        plan_id => Some(plan_id.to_owned()),
    }
}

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
    if let Some(sub_id) = local_cli_subscription_id(trimmed) {
        let linked = match sub_id {
            "opencode" => "opencode_go".to_owned(),
            other => canonical_subscription_id(other),
        };
        return (ProviderRole::SubscriptionPrimary, Some(linked));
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
            "glm_coding_plan" => (
                "Zhipu BigModel API",
                "https://open.bigmodel.cn/api/paas/v4",
                "openai_chat",
                "openai",
                "",
                "https://open.bigmodel.cn/usercenter/proj-mgmt/apikeys",
            ),
            "baidu_token_plan" => (
                "Baidu Qianfan API",
                "https://qianfan.baidubce.com/v2",
                "openai_chat",
                "openai",
                "baidu",
                "https://console.bce.baidu.com/iam/#/iam/apikey/list",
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

pub fn account_default_scope(method: &str) -> &'static str {
    if method.trim() == "api_credit" {
        "api_credit"
    } else {
        "primary"
    }
}

pub fn is_valid_account_method(method: &str) -> bool {
    ACCOUNT_METHODS.contains(&method.trim())
}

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

pub fn preferred_provider_rank_for_protocol(
    provider_id: &str,
    preferred_provider_id: &str,
    protocol: &str,
    plan_subscription_ids: &BTreeSet<String>,
) -> u8 {
    let preferred = preferred_provider_id.trim();
    if protocol == "local_cli" {
        if !preferred.is_empty() && provider_id == preferred {
            return 0;
        }
        // In auto mode, native HTTP/OAuth routes rank 0 so they always win over
        // local_cli (rank 1); local_cli wins automatically when it is the sole route.
        if preferred.is_empty() {
            return 1;
        }
        return 3;
    }
    preferred_provider_rank(provider_id, preferred_provider_id, plan_subscription_ids)
}

pub fn channel_tier(provider_id: &str, plan_subscription_ids: &BTreeSet<String>) -> u8 {
    match classify_provider(provider_id, plan_subscription_ids).0 {
        ProviderRole::SubscriptionPrimary => 0,
        ProviderRole::SubscriptionApiCredit => 1,
        ProviderRole::Standalone => 2,
    }
}

fn provider_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-z0-9][a-z0-9_.-]{0,63}$").expect("static provider regex"))
}

fn account_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^oa_[0-9a-f]{32}$").expect("static account regex"))
}

fn subject_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[0-9a-f]{64}$").expect("static subject regex"))
}

fn secret_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^oauth_[0-9a-f]{32}$").expect("static secret regex"))
}

const ACCOUNT_FIELDS: &[&str] = &[
    "account_id",
    "alias",
    "credential_id",
    "expires_at",
    "is_default",
    "method",
    "provider",
    "secret_reference",
    "subject_fingerprint",
];

/// Validate and sort `subscription_accounts` rows (exact parity with `subscription_accounts`).
pub fn normalize_accounts(rows: &Value) -> Result<Vec<Value>, RoutingError> {
    let invalid =
        || RoutingError::routing("Invalid subscription account metadata").with_field(ACCOUNT_FIELD);
    let Some(list) = rows.as_array() else {
        return Err(invalid());
    };
    let mut accounts: BTreeSet<String> = BTreeSet::new();
    let mut subjects: BTreeSet<(String, String)> = BTreeSet::new();
    let mut references: BTreeSet<String> = BTreeSet::new();
    let mut credentials: BTreeSet<(String, String)> = BTreeSet::new();
    let mut defaults: BTreeSet<(String, &'static str)> = BTreeSet::new();
    let mut normalized: Vec<(String, String, Value)> = Vec::with_capacity(list.len());

    for raw in list {
        let Some(obj) = as_plain_object(raw) else {
            return Err(invalid());
        };
        let mut row = obj.clone();
        row.entry("method".to_owned())
            .or_insert_with(|| Value::String("browser".to_owned()));
        row.entry("credential_id".to_owned())
            .or_insert_with(|| Value::String(String::new()));
        if row.len() != ACCOUNT_FIELDS.len() || !ACCOUNT_FIELDS.iter().all(|k| row.contains_key(*k))
        {
            return Err(invalid());
        }
        let Some(provider) = row.get("provider").and_then(Value::as_str) else {
            return Err(invalid());
        };
        let Some(account) = row.get("account_id").and_then(Value::as_str) else {
            return Err(invalid());
        };
        let Some(subject) = row.get("subject_fingerprint").and_then(Value::as_str) else {
            return Err(invalid());
        };
        let Some(reference) = row.get("secret_reference").and_then(Value::as_str) else {
            return Err(invalid());
        };
        let Some(alias) = row.get("alias").and_then(Value::as_str) else {
            return Err(invalid());
        };
        let Some(method) = row.get("method").and_then(Value::as_str) else {
            return Err(invalid());
        };
        let Some(credential) = row.get("credential_id").and_then(Value::as_str) else {
            return Err(invalid());
        };
        let Some(is_default) = row.get("is_default").and_then(Value::as_bool) else {
            return Err(invalid());
        };
        let Some(expiry) = row.get("expires_at").and_then(as_finite_f64) else {
            return Err(invalid());
        };
        if !provider_re().is_match(provider)
            || !account_re().is_match(account)
            || !subject_re().is_match(subject)
            || !ACCOUNT_METHODS.contains(&method)
            || credential.chars().count() > 256
            || credential.chars().any(|c| (c as u32) < 32)
            || alias.chars().count() > 128
            || (!alias.is_empty() && !py_is_printable(alias))
            || !(0.0..=MAX_EXPIRY_TIMESTAMP).contains(&expiry)
        {
            return Err(invalid());
        }
        if matches!(method, "api_key" | "api_credit") {
            if !reference.is_empty() || credential.is_empty() {
                return Err(invalid());
            }
        } else if method == "local_cli" {
            if !reference.is_empty() || !credential.is_empty() {
                return Err(invalid());
            }
        } else if !reference.is_empty() && !secret_re().is_match(reference) {
            return Err(invalid());
        }
        if accounts.contains(account)
            || subjects.contains(&(provider.to_owned(), subject.to_owned()))
        {
            return Err(invalid());
        }
        if !reference.is_empty() && references.contains(reference) {
            return Err(invalid());
        }
        if !credential.is_empty()
            && credentials.contains(&(provider.to_owned(), credential.to_owned()))
        {
            return Err(invalid());
        }
        accounts.insert(account.to_owned());
        subjects.insert((provider.to_owned(), subject.to_owned()));
        if !reference.is_empty() {
            references.insert(reference.to_owned());
        }
        if !credential.is_empty() {
            credentials.insert((provider.to_owned(), credential.to_owned()));
        }
        if is_default {
            let default_key = (provider.to_owned(), account_default_scope(method));
            if !defaults.insert(default_key) {
                return Err(invalid());
            }
        }
        normalized.push((provider.to_owned(), account.to_owned(), Value::Object(row)));
    }
    normalized.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
    Ok(normalized.into_iter().map(|(_, _, row)| row).collect())
}

/// Preserve private account metadata on generic aggregate writes.
pub fn retain_private_accounts(
    candidate: &Value,
    current: &Value,
    account_mutation: bool,
) -> Result<Value, RoutingError> {
    if account_mutation {
        return Ok(candidate.clone());
    }
    let Some(cand_obj) = as_plain_object(candidate) else {
        return Ok(candidate.clone());
    };
    let cur_obj = as_plain_object(current);
    let default_empty = Value::Array(Vec::new());
    let current_accounts = cur_obj
        .and_then(|c| c.get(ACCOUNT_FIELD))
        .unwrap_or(&default_empty);
    if let Some(cand_accounts) = cand_obj.get(ACCOUNT_FIELD) {
        if cand_accounts != current_accounts {
            return Err(RoutingError::routing(
                "Subscription accounts require their lifecycle service",
            )
            .with_kind("subscription_account_lifecycle_required"));
        }
    }
    if let Some(cur_accounts) = cur_obj.and_then(|c| c.get(ACCOUNT_FIELD)) {
        let mut merged = cand_obj.clone();
        merged.insert(ACCOUNT_FIELD.to_owned(), cur_accounts.clone());
        return Ok(Value::Object(merged));
    }
    Ok(candidate.clone())
}

/// Validate the private `subscription_tiers` map (`provider -> tier | None`).
pub fn normalize_subscription_tiers(value: &Value) -> Result<Map<String, Value>, RoutingError> {
    let invalid =
        || RoutingError::routing("Invalid subscription tier selection").with_field(TIER_FIELD);
    let Some(obj) = as_plain_object(value) else {
        return Err(invalid());
    };
    let mut pairs: Vec<(String, Value)> = Vec::with_capacity(obj.len());
    for (provider, tier) in obj {
        if !provider_re().is_match(provider) {
            return Err(invalid());
        }
        if tier.is_null() {
            pairs.push((provider.clone(), Value::Null));
            continue;
        }
        let Some(t) = tier.as_str() else {
            return Err(invalid());
        };
        if t.is_empty() || t.chars().count() > 128 || !py_is_printable(t) {
            return Err(invalid());
        }
        pairs.push((provider.clone(), Value::String(t.to_owned())));
    }
    pairs.sort_by(|a, b| a.0.cmp(&b.0));
    let mut out = Map::with_capacity(pairs.len());
    for (k, v) in pairs {
        out.insert(k, v);
    }
    Ok(out)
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
