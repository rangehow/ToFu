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
            "dall-e",
            "tts-",
            "whisper",
            "omni-moderation",
            "text-moderation",
            "babbage-",
            "davinci-",
            "computer-use-",
            "text-embedding-",
            "deep-research-",
            "sora",
        ],
    ),
    ("anthropic", &["claude"]),
    (
        "google",
        &[
            "gemini",
            "gemma",
            "lyria",
            "imagen",
            "veo",
            "nano-banana",
            "genie-",
            "chirp-",
        ],
    ),
    ("deepseek", &["deepseek"]),
    ("moonshot", &["kimi", "moonshot"]),
    ("zhipu", &["glm", "chatglm", "cog"]),
    (
        "minimax",
        &["minimax", "abab", "hailuo", "speech-0", "speech-2."],
    ),
    (
        "bytedance",
        &["doubao", "seed-", "seedream", "seedance", "dola", "skylark"],
    ),
    ("meituan", &["longcat", "meituan"]),
    ("tencent", &["hunyuan", "hy"]),
    (
        "alibaba",
        &[
            "qwen",
            "qwq",
            "qvq",
            "tongyi",
            "wan",
            "wanx",
            "cosyvoice",
            "paraformer",
        ],
    ),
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
    if text
        .as_bytes()
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"models/"))
        && text
            .as_bytes()
            .get(7)
            .is_some_and(u8::is_ascii_alphanumeric)
    {
        return &text[7..];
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

/// Strip trailing channel/tier plus speed/preview variant suffixes (`-fast`,
/// `_fast`, `:fast`, `-highspeed`, `_highspeed`, `:highspeed`, `-high-speed`,
/// `_high_speed`, `-turbo`, `-preview`, `-latest`, `-beta`, `-alpha`, `-exp`,
/// `-experimental`) so auto-discovery can detect when a newly listed variant
/// belongs to a base model the owner explicitly disabled on an access (e.g.
/// `glm-5.3-fast` -> `glm-5.3`, `kimi-k3.1-pro-fast` -> `kimi-k3.1-pro`,
/// `kimi-k2.7-code-highspeed` -> `kimi-k2.7-code`, `step-5-preview` -> `step-5`).
pub fn strip_speed_variant_suffix(model_id: &str) -> &str {
    let mut cur = strip_channel_tier_suffix(model_id).trim();
    loop {
        let lower = cur.to_ascii_lowercase();
        let mut changed = false;
        for suffix in [
            "-experimental",
            "-high-speed",
            "_high_speed",
            "-highspeed",
            "_highspeed",
            ":highspeed",
            "-preview",
            "-latest",
            "-turbo",
            "-fast",
            "_fast",
            ":fast",
            "-beta",
            "-alpha",
            "-exp",
        ] {
            if lower.ends_with(suffix) && cur.len() > suffix.len() {
                let candidate = &cur[..cur.len() - suffix.len()];
                if !candidate.is_empty() {
                    cur = strip_channel_tier_suffix(candidate).trim();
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

/// True when `model_id` names a speed-premium / accelerated variant of an
/// identical underlying model (`-fast`, `_fast`, `:fast`, `-highspeed`,
/// `_highspeed`, `:highspeed`, `-high-speed`, `_high_speed`) that charges a
/// higher per-token rate or subscription quota multiplier for lower latency
/// rather than higher intelligence.
///
/// Standalone budget/lightweight families whose official model name ends in
/// `-fast` (such as xAI's `grok-4-fast` / `grok-4.1-fast`) and smaller-model
/// tiers (`-flash`, `-lite`, `-mini`, `-nano`) return `false`.
pub fn is_speed_premium_model_id(model_id: &str) -> bool {
    let stripped = strip_routing_decoration(model_id);
    let base = strip_channel_tier_suffix(&stripped).trim();
    if base.is_empty() {
        return false;
    }
    let lower = base.to_ascii_lowercase();
    for suffix in [
        "-high-speed",
        "_high_speed",
        "-highspeed",
        "_highspeed",
        ":highspeed",
    ] {
        if lower.ends_with(suffix) && lower.len() > suffix.len() {
            return true;
        }
    }
    // xAI Grok-4 fast models (`grok-4-fast`, `grok-4.1-fast`, ...) are
    // standalone budget models priced far below Grok-4 flagships, not
    // speed-premium clones.
    if lower.starts_with("grok-4") && lower.ends_with("-fast") {
        return false;
    }
    for suffix in ["-fast", "_fast", ":fast"] {
        if lower.ends_with(suffix) && lower.len() > suffix.len() {
            return true;
        }
    }
    false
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

/// Known brand display name for a canonical creator identifier, or `None` for
/// custom/unknown creator IDs so callers can apply their own fallback formatting.
pub fn known_creator_display_name(creator_id: &str) -> Option<&'static str> {
    match creator_id {
        "openai" => Some("OpenAI"),
        "anthropic" => Some("Anthropic"),
        "google" => Some("Google"),
        "deepseek" => Some("DeepSeek"),
        "moonshot" => Some("Moonshot"),
        "zhipu" => Some("Zhipu"),
        "minimax" => Some("MiniMax"),
        "bytedance" => Some("ByteDance"),
        "meituan" => Some("Meituan"),
        "tencent" => Some("Tencent"),
        "alibaba" => Some("Alibaba"),
        "meta" => Some("Meta"),
        "mistral" => Some("Mistral"),
        "xai" => Some("xAI"),
        "stepfun" => Some("StepFun"),
        "cohere" => Some("Cohere"),
        "nvidia" => Some("NVIDIA"),
        "microsoft" => Some("Microsoft"),
        "amazon" => Some("Amazon"),
        "perplexity" => Some("Perplexity"),
        "xiaomi" => Some("Xiaomi"),
        "bailing" => Some("InclusionAI"),
        "kuaishou" => Some("Kuaishou"),
        "pixverse" => Some("PixVerse"),
        "runway" => Some("Runway"),
        "thinkingmachines" => Some("Thinking Machines"),
        "openbmb" => Some("OpenBMB"),
        "opencode" => Some("OpenCode"),
        "antigravity" => Some("Antigravity"),
        _ => None,
    }
}

/// Canonical display name for any creator identifier (falls back to
/// `canonical_display_name` for custom/unknown creators).
pub fn creator_display_name(creator_id: &str) -> String {
    known_creator_display_name(creator_id)
        .map(str::to_owned)
        .unwrap_or_else(|| crate::display_names::canonical_display_name(creator_id))
}

/// True when *model_id* belongs to the Claude family (mirrors `lib.model_info._family.is_claude`).
pub fn is_claude_model(model_id: &str) -> bool {
    let lower = model_id.to_lowercase();
    lower.contains("claude") || lower.contains("anthropic") || lower.contains("fable")
}

/// Valid `model_kind` enum values matching `contracts/model_routing_v2.schema.json`.
pub const VALID_MODEL_KINDS: &[&str] = &[
    "chat",
    "image_generation",
    "video_generation",
    "audio_generation",
    "speech_synthesis",
    "speech_recognition",
    "embedding",
    "reranking",
    "realtime",
    "moderation",
    "auxiliary",
];

/// Valid `service_tier` enum values matching `contracts/model_routing_v2.schema.json`.
pub const VALID_SERVICE_TIERS: &[&str] = &["paid", "subscription", "free"];

/// Valid `enablement_source` enum values matching `contracts/model_routing_v2.schema.json`.
pub const VALID_ENABLEMENT_SOURCES: &[&str] =
    &["owner_explicit", "auto_admitted", "catalog_default"];

/// Single authoritative task-kind classifier shared by HTTP provider discovery,
/// CLI catalog reconciliation, and public read-boundary projections so non-chat
/// media/audio/realtime/embedding/moderation/auxiliary endpoints never pollute
/// the chat model picker.
pub fn infer_model_kind_from_id(raw_id: &str) -> &'static str {
    let decorated = strip_routing_decoration(raw_id);
    let tier_stripped = strip_channel_tier_suffix(&decorated);
    let lower = tier_stripped.trim().to_ascii_lowercase();
    let tail = lower.rsplit_once('/').map_or(lower.as_str(), |(_, t)| t);
    if tail.is_empty() {
        return "auxiliary";
    }
    if [
        "embedding",
        "embed-",
        "text-embedding",
        "bge-m3",
        "bge-large",
        "bge-base",
        "gte-",
    ]
    .iter()
    .any(|p| tail.contains(p))
    {
        return "embedding";
    }
    if tail.contains("rerank") {
        return "reranking";
    }
    if tail == "moderation"
        || tail.starts_with("omni-moderation")
        || tail.starts_with("text-moderation")
        || tail.contains("-moderation")
        || tail.contains("_moderation")
    {
        return "moderation";
    }
    if tail.starts_with("gpt-realtime")
        || tail.contains("-realtime")
        || tail.starts_with("gpt-audio")
        || tail.contains("-native-audio")
        || tail.starts_with("gpt-live")
        || tail.ends_with("-live")
        || tail.contains("-live-")
    {
        return "realtime";
    }
    if [
        "image-gen",
        "image_generation",
        "gpt-image",
        "dall-e",
        "imagen",
        "nano-banana",
        "qwen-image",
        "seedream",
        "doubao-seedream",
        "wanx",
        "image-01",
        "minimax-image",
        "kolors",
        "kling-image",
        "flux-",
        "midjourney",
        "stable-diffusion",
        "-image-preview",
        "-image",
    ]
    .iter()
    .any(|p| tail.contains(p))
        || (tail.starts_with("wan") && (tail.contains("image") || tail.contains("t2i")))
    {
        return "image_generation";
    }
    if [
        "sora",
        "veo",
        "kling",
        "genie-",
        "seedance",
        "hailuo",
        "minimax-h3",
        "pixverse",
        "vidu",
        "grok-imagine-video",
        "gen4",
    ]
    .iter()
    .any(|p| tail.contains(p))
        || tail.ends_with("-video")
        || tail.contains("-video-")
        || (tail.starts_with("wan")
            && (tail.contains("t2v") || tail.contains("i2v") || tail.contains("kf2v")))
    {
        return "video_generation";
    }
    if ["lyria", "suno", "udio", "chirp-v"]
        .iter()
        .any(|p| tail.contains(p))
        || tail.starts_with("music-")
        || tail.contains("-music")
    {
        return "audio_generation";
    }
    if [
        "-tts",
        "tts-",
        "text-to-speech",
        "cosyvoice",
        "fish-speech",
        "qwen-tts",
        "speech-01",
        "speech-02",
        "speech-2.",
        "minimax-speech",
    ]
    .iter()
    .any(|p| tail.contains(p))
        || tail == "tts"
    {
        return "speech_synthesis";
    }
    if [
        "transcribe",
        "whisper",
        "-asr",
        "speech-to-text",
        "paraformer",
    ]
    .iter()
    .any(|p| tail.contains(p))
    {
        return "speech_recognition";
    }
    if matches!(
        tail,
        "babbage-002" | "davinci-002" | "aqa" | "codex-auto-review" | "decision-model"
    ) || tail.contains("computer-use")
        || tail.contains("deep-research")
        || tail.starts_with("gemini-robotics-")
        || tail.starts_with("gemini-decision")
        || tail.contains("-decision-")
        || tail.ends_with("-decision")
        || tail.starts_with("gemini-omni")
        || tail.starts_with("antigravity-preview")
    {
        return "auxiliary";
    }
    "chat"
}

/// Map a non-chat `model_kind` to its task capability tag in `KNOWN_CAPABILITIES`
/// (`image_gen`, `video_gen`, `audio_gen`, `tts`, `transcription`, `embedding`,
/// `reranking`). Returns `None` for `"chat"` and kinds without a separate media
/// capability (`realtime`, `moderation`, `auxiliary`).
pub fn non_chat_capability_for_kind(kind: &str) -> Option<&'static str> {
    match kind {
        "embedding" => Some("embedding"),
        "reranking" => Some("reranking"),
        "image_generation" => Some("image_gen"),
        "video_generation" => Some("video_gen"),
        "audio_generation" => Some("audio_gen"),
        "speech_synthesis" => Some("tts"),
        "speech_recognition" => Some("transcription"),
        _ => None,
    }
}

/// Canonical normalized wire identity shared by HTTP discovery (`auto_discovery`,
/// `catalog`, `providers`) and local CLI reconciliation (`cli_catalog`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NormalizedWireIdentity {
    pub raw_wire: String,
    pub channel_prefix: Option<String>,
    pub had_models_resource_prefix: bool,
    pub stripped_wire: String,
    pub canonical_slug: String,
    pub inferred_creator: Option<&'static str>,
    pub wire_signals_free: bool,
    pub model_kind: &'static str,
}

fn is_opaque_generic_slug(slug_lower: &str) -> bool {
    matches!(
        slug_lower,
        "" | "auto" | "default" | "chat-latest" | "latest" | "decision-model-preview" | "router"
    )
}

/// Single authoritative wire-ID normalizer: strips `models/`, regional prefixes,
/// creator namespaces, relay publisher prefixes (`opencode-go/`, `opencode/`,
/// `openrouter/`, etc.), and supply-channel tier suffixes (`-free`, `:free`,
/// `-contributor`), while inferring deterministic creator identity and `model_kind`.
pub fn normalize_wire_identity(
    raw_wire: &str,
    provider_brand_hint: Option<&str>,
) -> NormalizedWireIdentity {
    let trimmed = raw_wire.trim();
    let channel_prefix = trimmed
        .split_once('/')
        .map(|(head, _)| head.trim().to_ascii_lowercase())
        .filter(|h| !h.is_empty());
    let had_models_resource_prefix = trimmed
        .as_bytes()
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"models/"))
        && trimmed
            .as_bytes()
            .get(7)
            .is_some_and(u8::is_ascii_alphanumeric);

    let stripped_wire = strip_routing_decoration(trimmed);
    let canonical_slug_ref = strip_channel_tier_suffix(&stripped_wire).trim();
    let canonical_slug = if canonical_slug_ref.is_empty() {
        stripped_wire.clone()
    } else {
        canonical_slug_ref.to_owned()
    };

    let stripped_lower = stripped_wire.to_ascii_lowercase();
    let wire_signals_free = stripped_lower.ends_with(":free")
        || stripped_lower.ends_with("-free")
        || stripped_lower.ends_with("-contributor-free");

    let slug_lower = canonical_slug.to_ascii_lowercase();
    let inferred_creator = if is_opaque_generic_slug(&slug_lower) {
        None
    } else {
        creator_family(trimmed)
            .or_else(|| creator_family(&canonical_slug))
            .or_else(|| {
                channel_prefix.as_deref().and_then(|ns| {
                    NAMESPACE_FAMILIES
                        .iter()
                        .find(|(k, _)| *k == ns)
                        .map(|(_, fam)| *fam)
                })
            })
            .or(had_models_resource_prefix.then_some("google"))
            .or_else(|| {
                provider_brand_hint
                    .map(str::trim)
                    .filter(|b| !b.is_empty())
                    .and_then(brand_family)
            })
    };

    let model_kind = infer_model_kind_from_id(&canonical_slug);

    NormalizedWireIdentity {
        raw_wire: trimmed.to_owned(),
        channel_prefix,
        had_models_resource_prefix,
        stripped_wire,
        canonical_slug,
        inferred_creator,
        wire_signals_free,
        model_kind,
    }
}

/// Infer default commercial `service_tier` from provider/credential context and
/// explicit `free_tier` signal without ever conflating paid/subscription routes
/// with free-tier routes.
pub fn infer_service_tier(
    provider_id: &str,
    protocol: Option<&str>,
    credential_kind: Option<&str>,
    free_tier: bool,
) -> &'static str {
    if free_tier {
        return "free";
    }
    if protocol == Some("local_cli")
        || matches!(
            credential_kind,
            Some("oauth" | "subscription" | "local_identity")
        )
        || provider_id.starts_with("oauth_")
        || provider_id.starts_with("sub_")
        || provider_id.starts_with("local_cli:")
        || provider_id == "opencode_go"
        || provider_id.contains("token_plan")
        || provider_id.contains("coding_plan")
    {
        return "subscription";
    }
    "paid"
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

    #[test]
    fn strips_speed_variants_and_classifies_auxiliary_endpoints() {
        assert_eq!(strip_speed_variant_suffix("glm-5.3-fast"), "glm-5.3");
        assert_eq!(
            strip_speed_variant_suffix("kimi-k3.1-pro-fast"),
            "kimi-k3.1-pro"
        );
        assert_eq!(
            strip_speed_variant_suffix("kimi-k2.7-code-highspeed"),
            "kimi-k2.7-code"
        );
        assert_eq!(
            strip_speed_variant_suffix("MiniMax-M2.7-highspeed"),
            "MiniMax-M2.7"
        );
        assert_eq!(strip_speed_variant_suffix("step-5-preview"), "step-5");
        assert_eq!(strip_speed_variant_suffix("gpt-6.4-nova"), "gpt-6.4-nova");

        // Speed-premium classifier detects accelerated clones while sparing
        // standard, flash, and xAI Grok-4 budget models.
        for premium in [
            "deepseek-v4.1-flash-fast",
            "kimi-k3.1-pro-fast",
            "glm-5.3-fast",
            "opencode/glm-5.3-fast",
            "kimi-k2.7-code-highspeed",
            "kimi-k3.1-pro-highspeed",
            "MiniMax-M2.1-highspeed",
            "claude-opus-4-6-fast",
            "gpt-5.4:fast",
            "model_high_speed",
        ] {
            assert!(
                is_speed_premium_model_id(premium),
                "expected {premium} to be classified as speed-premium"
            );
        }
        for standard in [
            "deepseek-v4.1-flash-1214",
            "gemini-3.5-flash",
            "MiniMax-M3.1-Flash",
            "grok-4.1-fast",
            "grok-4-fast",
            "grok-code-fast-1",
            "kimi-k3.1-pro",
            "glm-5.3",
            "gpt-5.4",
            "",
        ] {
            assert!(
                !is_speed_premium_model_id(standard),
                "expected {standard} NOT to be classified as speed-premium"
            );
        }

        assert_eq!(
            infer_model_kind_from_id("gemini-2.5-computer-use-preview-10-2025"),
            "auxiliary"
        );
        assert_eq!(infer_model_kind_from_id("gpt-6-luna-decision"), "auxiliary");
        assert_eq!(infer_model_kind_from_id("gemini-decision-1"), "auxiliary");
        assert_eq!(
            infer_model_kind_from_id("gemini-deep-research-pro"),
            "auxiliary"
        );
        assert_eq!(infer_model_kind_from_id("glm-5.3-fast"), "chat");
    }
}
