//! Creator identity and routing-decoration stripping, ported from
//! `packages/tofu-model-routing/src` and `_creator_families`.

use std::collections::BTreeSet;
use std::sync::OnceLock;

use regex::Regex;

pub const FAMILY_BRAND_KEYS: &[(&str, &[&str])] = &[
    ("openai", &["openai"]),
    ("anthropic", &["anthropic", "claude"]),
    ("google", &["google", "gemini", "gemma"]),
    ("deepseek", &["deepseek"]),
    ("moonshot", &["moonshot", "kimi"]),
    ("zhipu", &["zhipu", "glm", "zai"]),
    ("minimax", &["minimax", "abab", "hailuo"]),
    ("bytedance", &["bytedance", "doubao", "dola", "seed"]),
    ("meituan", &["meituan", "longcat"]),
    ("tencent", &["tencent", "hunyuan"]),
    ("alibaba", &["alibaba", "qwen", "tongyi", "qwq"]),
    ("meta", &["meta", "llama"]),
    (
        "mistral",
        &[
            "mistral",
            "mixtral",
            "ministral",
            "codestral",
            "pixtral",
            "magistral",
            "voxtral",
        ],
    ),
    ("xai", &["xai", "grok", "spacex"]),
    ("stepfun", &["stepfun", "step"]),
    ("cohere", &["cohere", "command"]),
    ("nvidia", &["nvidia", "nemotron"]),
    ("microsoft", &["microsoft", "phi"]),
    ("amazon", &["amazon", "nova"]),
    ("perplexity", &["perplexity", "sonar"]),
    ("xiaomi", &["xiaomi", "mimo"]),
    ("bailing", &["bailing", "inclusionai"]),
    ("kuaishou", &["kuaishou", "kling"]),
    ("pixverse", &["pixverse"]),
    ("runway", &["runway"]),
    ("luma", &["luma"]),
    (
        "thinkingmachines",
        &["thinkingmachines", "thinking machines", "inkling"],
    ),
    ("openbmb", &["openbmb", "minicpm"]),
];

pub const FAMILY_ID_PREFIXES: &[(&str, &[&str])] = &[
    (
        "openai",
        &[
            "gpt",
            "o1",
            "o3",
            "o4",
            "chatgpt",
            "codex",
            "text-embedding-",
            "deep-research-",
        ],
    ),
    ("anthropic", &["claude"]),
    ("google", &["gemini", "gemma", "lyria"]),
    ("deepseek", &["deepseek"]),
    ("moonshot", &["kimi", "moonshot"]),
    ("zhipu", &["glm", "chatglm", "cog"]),
    ("minimax", &["minimax", "abab", "hailuo"]),
    ("bytedance", &["doubao", "seed-", "dola", "skylark"]),
    ("meituan", &["longcat", "meituan"]),
    ("tencent", &["hunyuan", "hy"]),
    ("alibaba", &["qwen", "qwq", "qvq", "tongyi"]),
    ("meta", &["llama", "meta-", "muse-"]),
    (
        "mistral",
        &[
            "mistral",
            "mixtral",
            "ministral",
            "codestral",
            "pixtral",
            "magistral",
            "devstral",
            "labs-devstral",
            "voxtral",
        ],
    ),
    ("xai", &["grok"]),
    ("stepfun", &["step"]),
    ("cohere", &["command", "cohere"]),
    ("nvidia", &["nemotron"]),
    ("microsoft", &["phi-"]),
    ("amazon", &["nova-", "amazon"]),
    ("perplexity", &["sonar"]),
    ("xiaomi", &["mimo"]),
    ("bailing", &["ling-", "ring-"]),
    ("kuaishou", &["kling-"]),
    ("thinkingmachines", &["inkling"]),
    ("openbmb", &["minicpm"]),
];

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
    ("z-ai", "zhipu"),
    ("zai-org", "zhipu"),
    ("klingai", "kuaishou"),
    ("kuaishou", "kuaishou"),
    ("runwayml", "runway"),
    ("pixverse", "pixverse"),
    ("lumalabs", "luma"),
    ("alibaba", "alibaba"),
    ("upstage", "upstage"),
    ("stepfun", "stepfun"),
    ("stepfun-ai", "stepfun"),
    ("openbmb", "openbmb"),
    ("meituan", "meituan"),
    ("xiaomi", "xiaomi"),
    ("inclusionai", "bailing"),
    ("bailing", "bailing"),
    ("thinkingmachines", "thinkingmachines"),
];

const RELAY_PUBLISHERS: &[&str] = &[
    "aimlapi",
    "antigravity",
    "anyscale",
    "atlascloud",
    "aws",
    "azure",
    "baseten",
    "bedrock",
    "cerebras",
    "chutes",
    "cloudflare",
    "codex",
    "deepinfra",
    "featherless",
    "fireworks",
    "fireworksai",
    "friendli",
    "gmi",
    "gmicloud",
    "google-vertex",
    "groq",
    "huggingface",
    "hyperbolic",
    "infomaniak",
    "lambda",
    "lambdaai",
    "modelscope",
    "nebius",
    "novita",
    "opencode",
    "opencode-go",
    "openpipe",
    "openrouter",
    "parasail",
    "predibase",
    "replicate",
    "sambanova",
    "siliconflow",
    "together",
    "togetherai",
    "vertex",
    "workers-ai",
    "zai",
];

fn normalize_name(value: &str) -> String {
    value
        .to_lowercase()
        .chars()
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        .collect()
}

fn namespace_prefix_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)^(?:anthropic|openai|xai|x-ai|meta|google|deepseek(?:-ai)?|mistral(?:ai)?|cohere|ai21|amazon|qwen|minimax(?:ai)?|moonshot(?:ai)?|nvidia|microsoft|bytedance|tencent|zhipu|z-?ai(?:-org)?|alibaba|baai|ibm|openbmb|snowflake|liquid|upstage|stepfun(?:-ai)?|allenai|nous(?:research)?|teknium|stability(?:ai)?|meituan|xiaomi|inclusionai|bailing|thinkingmachines|klingai|kuaishou|runwayml|pixverse|lumalabs)[./]",
        )
        .expect("static namespace prefix regex")
    })
}

fn namespace_token_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^([a-z][a-z0-9-]*)[./]").expect("static namespace token regex")
    })
}

fn publisher_path_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^([a-z][a-z0-9-]*)/(.+)$").expect("static publisher path regex")
    })
}

fn relay_publisher_prefix_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        let mut sorted: Vec<&str> = RELAY_PUBLISHERS.to_vec();
        sorted.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        let pattern = format!(r"(?i)^(?:{})[-./]", sorted.join("|"));
        Regex::new(&pattern).expect("static relay publisher prefix regex")
    })
}

fn version_revision_suffix_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)[-.]v\d+:\d+$").expect("static version revision suffix regex")
    })
}

fn bare_revision_suffix_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[-.]?\d+:\d+$").expect("static bare revision suffix regex"))
}

fn version_suffix_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)[-.]v\d+$").expect("static version suffix regex"))
}

fn vertex_suffix_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)@(?:default|\d{8})$").expect("static vertex suffix regex"))
}

fn relay_channel_suffix_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)-(?:maas|contributor)$").expect("static relay channel suffix regex")
    })
}

fn snapshot_date_suffix_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"20\d{6}$").expect("static snapshot date suffix regex"))
}

fn quant_key_suffix_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?:fp8|fp16|fp32|bf16|int4|int8|awq|gptq)$")
            .expect("static quant key suffix regex")
    })
}

fn expert_width_key_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\d{2,3}e").expect("static expert width key regex"))
}

fn region_name_tag_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\s*\((?:Global|AU|AP|CA|EU|JP|SA|US)\)\s*$")
            .expect("static region name tag regex")
    })
}

fn display_head_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^([A-Za-z0-9]+)[\s\-_./:]").expect("static display head regex"))
}

fn strip_regional_prefix_once(text: &str) -> (&str, bool) {
    let lower = text.to_ascii_lowercase();
    for prefix in ["au.", "ap.", "ca.", "eu.", "jp.", "sa.", "us.", "global."] {
        if lower.starts_with(prefix) {
            let rest = &text[prefix.len()..];
            if namespace_token_re().is_match(rest) {
                return (rest, true);
            }
        }
    }
    (text, false)
}

fn strip_model_resource_prefix_once(text: &str) -> &str {
    if text.len() > 7 && text[..7].eq_ignore_ascii_case("models/") {
        let rest = &text[7..];
        if rest
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        {
            return rest;
        }
    }
    text
}

pub fn strip_region_display_tag(name: &str) -> String {
    region_name_tag_re().replace(name, "").trim().to_owned()
}

fn namespace_family(token: &str) -> Option<&'static str> {
    let lower = token.to_lowercase();
    if let Some((_, family)) = NAMESPACE_FAMILIES.iter().find(|(k, _)| *k == lower) {
        return Some(*family);
    }
    let normalized = normalize_name(&lower);
    let mut matched = BTreeSet::new();
    for &(family, keys) in FAMILY_BRAND_KEYS {
        if keys.iter().any(|key| {
            let nk = normalize_name(key);
            !nk.is_empty() && normalized.contains(&nk)
        }) {
            matched.insert(family);
        }
    }
    if matched.len() == 1 {
        matched.into_iter().next()
    } else {
        None
    }
}

fn id_prefix_family(model_id: &str) -> Option<&'static str> {
    let lower = model_id.to_lowercase();
    for &(family, prefixes) in FAMILY_ID_PREFIXES {
        if prefixes.iter().any(|p| lower.starts_with(p)) {
            return Some(family);
        }
    }
    None
}

fn strip_one_creator_namespace(text: &str) -> String {
    let stripped = namespace_prefix_re().replace(text, "");
    if stripped != text {
        return stripped.into_owned();
    }
    if let Some(caps) = publisher_path_re().captures(text) {
        let head = &caps[1];
        let tail = &caps[2];
        if let Some(family) = namespace_family(head) {
            if id_prefix_family(&strip_creator_namespace(tail)) == Some(family) {
                return tail.to_owned();
            }
        }
    }
    text.to_owned()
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
        let stripped = strip_model_resource_prefix_once(text);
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
        let after_resource = strip_model_resource_prefix_once(&text);
        let (after_regional, had_regional) = strip_regional_prefix_once(after_resource);
        regional = regional || had_regional;
        let mut stripped = strip_one_creator_namespace(after_regional);
        stripped = relay_publisher_prefix_re()
            .replace(&stripped, "")
            .into_owned();
        stripped = version_revision_suffix_re()
            .replace_all(&stripped, "")
            .into_owned();
        stripped = bare_revision_suffix_re()
            .replace_all(&stripped, "")
            .into_owned();
        if regional {
            stripped = version_suffix_re().replace_all(&stripped, "").into_owned();
        }
        stripped = vertex_suffix_re().replace_all(&stripped, "").into_owned();
        stripped = relay_channel_suffix_re()
            .replace_all(&stripped, "")
            .into_owned();
        if stripped == text {
            return text;
        }
        text = stripped;
    }
}

pub fn has_regional_prefix(model_id: &str) -> bool {
    strip_regional_prefix_once(model_id.trim()).1
}

/// Strip non-identity supply-channel tier suffixes (`:free`, `-free`, `:beta`,
/// `:extended`, `:thinking`, `:exacto`, `-contributor-free`, `-contributor`)
/// while preserving official dated snapshots and preview suffixes.
pub fn strip_channel_tier_suffix(model_id: &str) -> &str {
    let mut cur = model_id.trim();
    loop {
        let lower = cur.to_ascii_lowercase();
        let mut changed = false;
        for suffix in [
            "-contributor-free",
            "-contributor",
            ":free",
            "-free",
            ":beta",
            ":extended",
            ":thinking",
            ":exacto",
        ] {
            if lower.ends_with(suffix) && cur.len() > suffix.len() {
                let candidate = &cur[..cur.len() - suffix.len()];
                if !candidate.is_empty() {
                    cur = candidate;
                    changed = true;
                    break;
                }
            }
        }
        if !changed {
            return cur;
        }
    }
}

/// Split a trailing CLI/provider reasoning-effort suffix (`-minimal`, `-low`,
/// `-medium`, `-high`, `-xhigh`, `-max`, `-ultra`). Callers must only bind the
/// returned base when it uniquely matches a known official Model, never blindly
/// collapsing arbitrary model names (such as `qwen3-max`).
pub fn strip_effort_suffix(model_id: &str) -> Option<(&str, &str)> {
    let trimmed = model_id.trim();
    let lower = trimmed.to_ascii_lowercase();
    for effort in ["minimal", "low", "medium", "high", "xhigh", "max", "ultra"] {
        let suffix = format!("-{effort}");
        if lower.ends_with(&suffix) && trimmed.len() > suffix.len() {
            let base = &trimmed[..trimmed.len() - suffix.len()];
            if !base.is_empty() {
                return Some((base, effort));
            }
        }
    }
    None
}

pub fn canonical_key(model_id: &str) -> String {
    let key = normalize_name(&strip_routing_decoration(model_id));
    let key = snapshot_date_suffix_re().replace(&key, "");
    let key = quant_key_suffix_re().replace(&key, "");
    expert_width_key_re().replace_all(&key, "").into_owned()
}

pub fn merge_keys(model_id: &str, display_name: Option<&str>) -> BTreeSet<String> {
    let mut keys = BTreeSet::new();
    let id_key = canonical_key(model_id);
    if !id_key.is_empty() {
        keys.insert(id_key);
    }
    if let Some(dn) = display_name {
        let display = strip_region_display_tag(dn);
        if !display.is_empty() {
            let mut candidates = vec![display.clone()];
            if let Some(caps) = display_head_re().captures(&display) {
                let head_lower = caps[1].to_ascii_lowercase();
                let is_publisher = RELAY_PUBLISHERS.contains(&head_lower.as_str())
                    || NAMESPACE_FAMILIES.iter().any(|(k, _)| *k == head_lower);
                if is_publisher {
                    if let Some(whole) = caps.get(0) {
                        candidates.push(display[whole.end()..].trim().to_owned());
                    }
                }
            }
            for candidate in candidates {
                let key = normalize_name(&candidate);
                let key = snapshot_date_suffix_re().replace(&key, "");
                let key = quant_key_suffix_re().replace(&key, "");
                let key = expert_width_key_re().replace_all(&key, "");
                if key.len() >= 3 {
                    keys.insert(key.into_owned());
                }
            }
        }
    }
    keys
}

pub fn creator_family(model_id: &str) -> Option<&'static str> {
    let raw = model_id.trim().to_lowercase();
    if raw.is_empty() {
        return None;
    }
    let (after_regional, _) = strip_regional_prefix_once(&raw);
    if let Some(caps) = namespace_token_re().captures(after_regional) {
        let ns = &caps[1];
        if let Some((_, fam)) = NAMESPACE_FAMILIES.iter().find(|(k, _)| *k == ns) {
            return Some(*fam);
        }
    }
    let text = strip_routing_decoration(model_id).to_lowercase();
    if text.is_empty() {
        return None;
    }
    for &(family, prefixes) in FAMILY_ID_PREFIXES {
        if prefixes.iter().any(|p| text.starts_with(p)) {
            return Some(family);
        }
    }
    for &(family, keys) in FAMILY_BRAND_KEYS {
        if keys.iter().any(|k| text.contains(k)) {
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
        if keys.iter().any(|k| text.contains(k)) {
            return Some(family);
        }
    }
    None
}

/// True when *model_id* belongs to the Claude family (mirrors `lib.model_info._family.is_claude`).
pub fn is_claude_model(model_id: &str) -> bool {
    let lower = model_id.to_lowercase();
    lower.contains("claude") || lower.contains("anthropic") || lower.contains("fable")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_bedrock_vertex_and_relay_decorations() {
        assert_eq!(
            strip_routing_decoration("au.anthropic.claude-opus-4-5-v1:0"),
            "claude-opus-4-5"
        );
        assert_eq!(
            strip_routing_decoration("models/gemini-2.5-pro"),
            "gemini-2.5-pro"
        );
        assert_eq!(
            strip_routing_decoration("deepseek-ai/DeepSeek-V3"),
            "DeepSeek-V3"
        );
        assert_eq!(
            strip_routing_decoration("claude-opus-4-5@20250805"),
            "claude-opus-4-5"
        );
        assert_eq!(strip_creator_namespace("x-ai/grok-4"), "grok-4");
        assert_eq!(
            strip_creator_namespace("thinkingmachines/inkling-2-small"),
            "inkling-2-small"
        );
        assert_eq!(
            creator_family("au.anthropic.claude-opus-4-5-v1:0"),
            Some("anthropic")
        );
        assert_eq!(creator_family("deepseek-ai/DeepSeek-V3"), Some("deepseek"));
        assert_eq!(canonical_key("claude-opus-4-5-20251101"), "claudeopus45");
    }
}
