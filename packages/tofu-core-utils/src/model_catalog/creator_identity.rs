//! Creator identity attribution and decoration stripping for model ids.

use std::collections::{BTreeSet, HashSet};
use std::sync::LazyLock;

use regex::Regex;

use super::creator_families::{creator_providers_for, FAMILY_BRAND_KEYS, FAMILY_ID_PREFIXES};

const NAMESPACE_FAMILIES: &[(&str, &str)] = &[
    ("anthropic", "anthropic"),
    ("openai", "openai"),
    ("xai", "xai"),
    ("x-ai", "xai"),
    ("meta", "meta"),
    ("google", "google"),
    ("deepseek", "deepseek"),
    ("deepseek-ai", "deepseek"),
    ("mistral", "mistral"),
    ("mistralai", "mistral"),
    ("cohere", "cohere"),
    ("amazon", "amazon"),
    ("qwen", "alibaba"),
    ("minimax", "minimax"),
    ("minimaxai", "minimax"),
    ("moonshot", "moonshot"),
    ("moonshotai", "moonshot"),
    ("nvidia", "nvidia"),
    ("microsoft", "microsoft"),
    ("bytedance", "bytedance"),
    ("tencent", "tencent"),
    ("zhipu", "zhipu"),
    ("zai", "zhipu"),
    ("zai-org", "zhipu"),
    ("alibaba", "alibaba"),
    ("upstage", "upstage"),
    ("stepfun", "stepfun"),
    ("stepfun-ai", "stepfun"),
    ("openbmb", "openbmb"),
];

const RELAY_PUBLISHERS: &[&str] = &[
    "aimlapi",
    "anyscale",
    "atlascloud",
    "baseten",
    "cerebras",
    "chutes",
    "cloudflare",
    "deepinfra",
    "featherless",
    "fireworks",
    "fireworksai",
    "friendli",
    "gmi",
    "gmicloud",
    "groq",
    "huggingface",
    "hyperbolic",
    "infomaniak",
    "lambda",
    "lambdaai",
    "modelscope",
    "nebius",
    "novita",
    "openpipe",
    "openrouter",
    "parasail",
    "predibase",
    "replicate",
    "sambanova",
    "siliconflow",
    "together",
    "togetherai",
    "workers-ai",
    "zai",
];

static RE_REGIONAL_HEAD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(?:au|ap|ca|eu|jp|sa|us|global)\.").expect("valid regex"));

static RE_NS_NEXT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^[a-z][a-z0-9-]*[./]").expect("valid regex"));

static RE_NAMESPACE_PREFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:anthropic|openai|xai|x-ai|meta|google|deepseek(?:-ai)?|mistral(?:ai)?|cohere|ai21|amazon|qwen|minimax(?:ai)?|moonshot(?:ai)?|nvidia|microsoft|bytedance|tencent|zhipu|zai(?:-org)?|alibaba|baai|ibm|openbmb|snowflake|liquid|upstage|stepfun(?:-ai)?|allenai|nous(?:research)?|teknium|stability(?:ai)?)[./]",
    )
    .expect("valid regex")
});

static RE_NAMESPACE_TOKEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^([a-z][a-z0-9-]*)[./]").expect("valid regex"));

static RE_PUBLISHER_PATH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^([a-z][a-z0-9-]*)/(.+)$").expect("valid regex"));

static RE_RELAY_PUBLISHER_PREFIX: LazyLock<Regex> = LazyLock::new(|| {
    let mut sorted: Vec<&str> = RELAY_PUBLISHERS.to_vec();
    sorted.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    let pattern = format!(r"(?i)^(?:{})[-./]", sorted.join("|"));
    Regex::new(&pattern).expect("valid regex")
});

static RE_VERSION_REVISION_SUFFIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)[-.]v\d+:\d+$").expect("valid regex"));

static RE_BARE_REVISION_SUFFIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[-.]?\d+:\d+$").expect("valid regex"));

static RE_VERSION_SUFFIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)[-.]v\d+$").expect("valid regex"));

static RE_VERTEX_SUFFIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)@(?:default|\d{8})$").expect("valid regex"));

static RE_RELAY_CHANNEL_SUFFIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)-(?:maas|contributor)$").expect("valid regex"));

static RE_SNAPSHOT_DATE_SUFFIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"20\d{6}$").expect("valid regex"));

static RE_QUANT_KEY_SUFFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:fp8|fp16|fp32|bf16|int4|int8|awq|gptq)$").expect("valid regex")
});

static RE_EXPERT_WIDTH_KEY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\d{2,3}e").expect("valid regex"));

static RE_REGION_NAME_TAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\s*\((?:Global|AU|AP|CA|EU|JP|SA|US)\)\s*$").expect("valid regex")
});

static RE_DISPLAY_HEAD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([A-Za-z0-9]+)[\s\-_./:]").expect("valid regex"));

pub fn normalize_alnum(value: &str) -> String {
    value
        .to_lowercase()
        .chars()
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        .collect()
}

fn lookup_namespace_family(token: &str) -> Option<&'static str> {
    NAMESPACE_FAMILIES
        .iter()
        .find_map(|&(ns, fam)| (ns == token).then_some(fam))
}

fn is_relay_or_namespace_head(token: &str) -> bool {
    RELAY_PUBLISHERS.contains(&token) || lookup_namespace_family(token).is_some()
}

fn strip_regional_prefix(text: &str) -> (&str, bool) {
    if let Some(m) = RE_REGIONAL_HEAD.find(text) {
        let rest = &text[m.end()..];
        if RE_NS_NEXT.is_match(rest) {
            return (rest, true);
        }
    }
    (text, false)
}

fn strip_one_model_resource_prefix(text: &str) -> &str {
    if text.len() > 7 {
        let bytes = text.as_bytes();
        if bytes[..7].eq_ignore_ascii_case(b"models/") && bytes[7].is_ascii_alphanumeric() {
            return &text[7..];
        }
    }
    text
}

fn namespace_family(token: &str) -> Option<&'static str> {
    let lower = token.to_lowercase();
    if let Some(fam) = lookup_namespace_family(&lower) {
        return Some(fam);
    }
    let normalized = normalize_alnum(&lower);
    let mut families: HashSet<&'static str> = HashSet::new();
    for &(family, keys) in FAMILY_BRAND_KEYS {
        if keys.iter().any(|&key| {
            let norm_key = normalize_alnum(key);
            !norm_key.is_empty() && normalized.contains(&norm_key)
        }) {
            families.insert(family);
        }
    }
    if families.len() == 1 {
        families.into_iter().next()
    } else {
        None
    }
}

fn id_prefix_family(model_id: &str) -> Option<&'static str> {
    let lower = model_id.to_lowercase();
    for &(family, prefixes) in FAMILY_ID_PREFIXES {
        if prefixes.iter().any(|&prefix| lower.starts_with(prefix)) {
            return Some(family);
        }
    }
    None
}

fn strip_one_creator_namespace(text: &str) -> String {
    if let Some(m) = RE_NAMESPACE_PREFIX.find(text) {
        return text[m.end()..].to_owned();
    }
    if let Some(caps) = RE_PUBLISHER_PATH.captures(text) {
        if let (Some(ns), Some(rest)) = (caps.get(1), caps.get(2)) {
            if let Some(family) = namespace_family(ns.as_str()) {
                let inner = strip_creator_namespace(rest.as_str());
                if id_prefix_family(&inner) == Some(family) {
                    return rest.as_str().to_owned();
                }
            }
        }
    }
    text.to_owned()
}

pub fn strip_region_display_tag(name: &str) -> String {
    RE_REGION_NAME_TAG.replace(name, "").trim().to_owned()
}

pub fn strip_creator_namespace(model_id: &str) -> String {
    let mut text = model_id.trim().to_owned();
    loop {
        let stripped = strip_one_creator_namespace(&text);
        if stripped == text {
            return text;
        }
        text = stripped;
    }
}

pub fn strip_provider_resource_prefix(model_id: &str) -> String {
    let mut text = model_id.trim();
    loop {
        let stripped = strip_one_model_resource_prefix(text);
        if stripped == text {
            return text.to_owned();
        }
        text = stripped;
    }
}

pub fn strip_routing_decoration(model_id: &str) -> String {
    let mut text = model_id.trim().to_owned();
    let mut regional = false;
    loop {
        let after_resource = strip_one_model_resource_prefix(&text);
        let (after_regional, matched_regional) = strip_regional_prefix(after_resource);
        regional = regional || matched_regional;
        let mut stripped = strip_one_creator_namespace(after_regional);
        stripped = RE_RELAY_PUBLISHER_PREFIX
            .replace(&stripped, "")
            .into_owned();
        stripped = RE_VERSION_REVISION_SUFFIX
            .replace(&stripped, "")
            .into_owned();
        stripped = RE_BARE_REVISION_SUFFIX.replace(&stripped, "").into_owned();
        if regional {
            stripped = RE_VERSION_SUFFIX.replace(&stripped, "").into_owned();
        }
        stripped = RE_VERTEX_SUFFIX.replace(&stripped, "").into_owned();
        stripped = RE_RELAY_CHANNEL_SUFFIX.replace(&stripped, "").into_owned();
        if stripped == text {
            return text;
        }
        text = stripped;
    }
}

pub fn has_regional_prefix(model_id: &str) -> bool {
    strip_regional_prefix(model_id.trim()).1
}

fn dedupe_key_from_normalized(raw: &str) -> String {
    let key = normalize_alnum(raw);
    let key = RE_SNAPSHOT_DATE_SUFFIX.replace(&key, "");
    let key = RE_QUANT_KEY_SUFFIX.replace(&key, "");
    RE_EXPERT_WIDTH_KEY.replace_all(&key, "").into_owned()
}

pub fn canonical_key(model_id: &str) -> String {
    dedupe_key_from_normalized(&strip_routing_decoration(model_id))
}

pub fn merge_keys(model_id: Option<&str>, display_name: Option<&str>) -> Vec<String> {
    let mut keys: BTreeSet<String> = BTreeSet::new();
    if let Some(mid) = model_id {
        let id_key = canonical_key(mid);
        if !id_key.is_empty() {
            keys.insert(id_key);
        }
    }
    if let Some(dname) = display_name {
        let display = strip_region_display_tag(dname);
        if !display.is_empty() {
            let mut candidates: Vec<&str> = vec![display.as_str()];
            if let Some(caps) = RE_DISPLAY_HEAD.captures(&display) {
                if let (Some(full), Some(head)) = (caps.get(0), caps.get(1)) {
                    let head_lower = head.as_str().to_lowercase();
                    if is_relay_or_namespace_head(&head_lower) {
                        candidates.push(display[full.end()..].trim());
                    }
                }
            }
            for candidate in candidates {
                let key = dedupe_key_from_normalized(candidate);
                if key.len() >= 3 {
                    keys.insert(key);
                }
            }
        }
    }
    keys.into_iter().collect()
}

pub fn creator_family(model_id: &str) -> Option<&'static str> {
    let raw = model_id.trim().to_lowercase();
    if raw.is_empty() {
        return None;
    }
    let (after_regional, _) = strip_regional_prefix(&raw);
    if let Some(caps) = RE_NAMESPACE_TOKEN.captures(after_regional) {
        if let Some(ns) = caps.get(1) {
            if let Some(fam) = lookup_namespace_family(ns.as_str()) {
                return Some(fam);
            }
        }
    }
    let text = strip_routing_decoration(model_id).to_lowercase();
    if text.is_empty() {
        return None;
    }
    for &(family, prefixes) in FAMILY_ID_PREFIXES {
        if prefixes.iter().any(|&prefix| text.starts_with(prefix)) {
            return Some(family);
        }
    }
    for &(family, keys) in FAMILY_BRAND_KEYS {
        if keys.iter().any(|&key| text.contains(key)) {
            return Some(family);
        }
    }
    None
}

pub fn brand_family(brand: &str) -> Option<&'static str> {
    let text = brand.trim().to_lowercase();
    if text.is_empty() {
        return None;
    }
    for &(family, keys) in FAMILY_BRAND_KEYS {
        if keys.iter().any(|&key| text.contains(key)) {
            return Some(family);
        }
    }
    None
}

pub fn is_creator_row(provider_id: &str, family: Option<&str>) -> bool {
    let Some(fam) = family else {
        return false;
    };
    if fam.is_empty() {
        return false;
    }
    creator_providers_for(fam).is_some_and(|providers| providers.contains(&provider_id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_routing_decoration_cases() {
        let cases = [
            ("au.anthropic.claude-opus-4-6-v1", "claude-opus-4-6"),
            ("global.anthropic.claude-opus-5", "claude-opus-5"),
            (
                "us.anthropic.claude-haiku-4-5-20251001-v1:0",
                "claude-haiku-4-5-20251001",
            ),
            ("deepseek-ai/DeepSeek-V3", "DeepSeek-V3"),
            ("zai-org/glm-5-maas", "glm-5"),
            ("models/gemini-2.5-pro@default", "gemini-2.5-pro"),
            ("models/aqa", "aqa"),
            ("models/", "models/"),
            ("deepseek-v3", "deepseek-v3"),
            ("thinkingmachines/thinkingmachines/inkling", "inkling"),
            ("z-ai/glm-5.3-flashx-legal", "glm-5.3-flashx-legal"),
            ("inclusionai/ling-3.1-flash", "ling-3.1-flash"),
            ("bytedance-seed/seed-2.0-lite", "seed-2.0-lite"),
            ("aion-labs/aion-3.5", "aion-labs/aion-3.5"),
            ("xiaomi/glm-5", "xiaomi/glm-5"),
            ("xiaomi.mimo-v2.6-pro", "xiaomi.mimo-v2.6-pro"),
        ];
        for (raw, expected) in cases {
            assert_eq!(strip_routing_decoration(raw), expected, "raw={raw}");
        }
    }

    #[test]
    fn strip_creator_namespace_and_resource_prefix() {
        assert_eq!(strip_creator_namespace("zai-org/glm-5-maas"), "glm-5-maas");
        assert_eq!(
            strip_creator_namespace("au.anthropic.claude-opus-4-6-v1"),
            "au.anthropic.claude-opus-4-6-v1"
        );
        assert_eq!(
            strip_provider_resource_prefix("models/gemini-2.5-pro"),
            "gemini-2.5-pro"
        );
        assert_eq!(strip_provider_resource_prefix("models/"), "models/");
        assert!(has_regional_prefix("us.anthropic.claude-opus-5"));
        assert!(!has_regional_prefix("anthropic.claude-opus-5"));
    }

    #[test]
    fn canonical_key_and_merge_keys() {
        let base = canonical_key("claude-haiku-4-5");
        assert_eq!(canonical_key("claude-haiku-4-5-20251001"), base);
        assert_eq!(
            canonical_key("anthropic.claude-haiku-4-5-20251001-v1:0"),
            base
        );
        assert_eq!(canonical_key("global.anthropic.claude-haiku-4-5"), base);
        assert_eq!(canonical_key("claude-haiku-4-5@20251001"), base);
        assert_ne!(
            canonical_key("deepseek-v3"),
            canonical_key("deepseek-v3-0324")
        );

        let keys = merge_keys(Some("qwen/qwen3-next"), Some("Qwen/Qwen3-Next (Global)"));
        assert!(keys.contains(&"qwen3next".to_owned()));
        assert!(keys.contains(&"qwenqwen3next".to_owned()));
    }

    #[test]
    fn creator_and_brand_family_and_creator_row() {
        assert_eq!(creator_family("meta/esmfold"), Some("meta"));
        assert_eq!(
            creator_family("upstage/solar-10.7b-instruct"),
            Some("upstage")
        );
        assert_eq!(creator_family("us.deepseek.r1-v1:0"), Some("deepseek"));
        assert_eq!(creator_family("hy4-preview"), Some("tencent"));
        assert_eq!(creator_family("siliconflow/minicpm5-1b"), Some("openbmb"));
        assert_eq!(
            creator_family("thinkingmachines/inkling"),
            Some("thinkingmachines")
        );
        assert_eq!(creator_family("models/aqa"), None);
        assert_eq!(brand_family("Thinking Machines"), Some("thinkingmachines"));
        assert_eq!(brand_family("oauth"), None);
        assert!(is_creator_row("amazon-bedrock", Some("amazon")));
        assert!(!is_creator_row("amazon-bedrock", Some("anthropic")));
    }
}
