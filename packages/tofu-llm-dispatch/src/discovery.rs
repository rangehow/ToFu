//! Model discovery, brand detection, thinking-format inference, capability/RPM/cost
//! inference, OpenRouter pricing enrichment, and probe summaries.
//!
//! Pure-Rust authority for `lib/llm_dispatch/discovery/{_brand,_thinking,_capabilities,_discover,_probe}.py`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::IpAddr;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::url::{is_local_endpoint, parse_url, Cidr};

pub const DOMAIN_BRAND_MAP: &[(&str, &str, &str)] = &[
    ("api.deepseek.com", "deepseek", "DeepSeek"),
    ("dashscope.aliyuncs.com", "qwen", "Qwen (DashScope)"),
    ("maas.aliyuncs.com", "bailian", "Alibaba Bailian Token Plan"),
    ("ark.cn-beijing.volces.com", "doubao", "Doubao (Volcengine)"),
    ("api.minimax.io", "minimax", "MiniMax"),
    ("api.minimaxi.com", "minimax", "MiniMax"),
    ("api.minimax.chat", "minimax", "MiniMax"),
    ("open.bigmodel.cn", "glm", "GLM (Zhipu AI)"),
    ("openrouter.ai", "openrouter", "OpenRouter"),
    ("api.x.ai", "grok", "xAI (Grok)"),
    ("api.mistral.ai", "mistral", "Mistral AI"),
    ("siliconflow.cn", "siliconflow", "SiliconFlow"),
    ("api.moonshot.cn", "kimi", "Moonshot (Kimi)"),
    ("api.moonshot.ai", "kimi", "Moonshot (Kimi)"),
    ("api.baichuan-ai.com", "baichuan", "Baichuan"),
    ("api.stepfun.com", "stepfun", "StepFun (阶跃星辰)"),
    ("api.lingyiwanwu.com", "01ai", "Yi (零一万物)"),
    ("api.upstage.ai", "upstage", "Upstage"),
    (
        "generativelanguage.googleapis.com",
        "gemini",
        "Google Gemini",
    ),
    ("api.anthropic.com", "claude", "Anthropic"),
    ("api.openai.com", "openai", "OpenAI"),
    ("yeysai.com", "tsinghua", "YeysAI (Tsinghua)"),
    ("api.together.xyz", "together", "Together AI"),
    ("api.groq.com", "groq", "Groq"),
    ("api.fireworks.ai", "fireworks", "Fireworks AI"),
    ("api.perplexity.ai", "perplexity", "Perplexity"),
    ("api.cohere.ai", "cohere", "Cohere"),
    ("api.sambanova.ai", "sambanova", "SambaNova"),
    ("api.infini-ai.com", "infini", "Infini AI"),
    ("api.siliconflow.com", "siliconflow", "SiliconFlow"),
];

pub const CHAT_TEMPLATE_KWARGS_ENGINES: &[&str] = &["sglang", "vllm"];

pub const BALANCE_PROBE_PATHS: &[&str] = &[
    "/dashboard/billing/subscription",
    "/v1/dashboard/billing/subscription",
    "/billing/credit/grants",
    "/user/balance",
    "/balance",
];

fn title_case_python(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prev_cased = false;
    for ch in input.chars() {
        if ch.is_alphabetic() {
            if prev_cased {
                for lc in ch.to_lowercase() {
                    out.push(lc);
                }
            } else {
                for uc in ch.to_uppercase() {
                    out.push(uc);
                }
            }
            prev_cased = true;
        } else {
            out.push(ch);
            prev_cased = false;
        }
    }
    out
}

/// Detect `(brand_id, display_name)` from a provider base URL.
pub fn detect_brand(base_url: &str, cidrs: &[Cidr]) -> (String, String) {
    if base_url.is_empty() {
        return ("generic".to_owned(), "Custom Provider".to_owned());
    }
    let parsed = parse_url(base_url);
    let (hostname, port) = if parsed.port_invalid {
        (String::new(), None)
    } else {
        (parsed.hostname.unwrap_or_default(), parsed.port)
    };
    let hostname_lower = hostname.to_lowercase();

    if is_local_endpoint(base_url, cidrs) {
        let label = match port {
            Some(p) => format!("{hostname}:{p}"),
            None => hostname,
        };
        return ("local".to_owned(), format!("Local {label}"));
    }

    for &(domain_frag, brand_id, display_name) in DOMAIN_BRAND_MAP {
        if hostname_lower.contains(domain_frag) {
            return (brand_id.to_owned(), display_name.to_owned());
        }
    }

    if hostname.parse::<IpAddr>().is_ok() {
        let label = match port {
            Some(p) => format!("{hostname}:{p}"),
            None => hostname,
        };
        return ("generic".to_owned(), label);
    }

    let cleaned = hostname.replace("api.", "").replace("www.", "");
    let parts: Vec<&str> = cleaned.split('.').collect();
    let name_part = if parts.len() >= 2 {
        if !matches!(parts[0], "com" | "org" | "io" | "ai" | "cn") {
            parts[0]
        } else {
            parts[parts.len() - 2]
        }
    } else {
        "custom"
    };
    let display = title_case_python(&name_part.replace(['-', '_'], " "));
    ("generic".to_owned(), display)
}

static THINKING_HINTS: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
    vec![
        (
            Regex::new(r"(?i)claude|anthropic|fable").unwrap(),
            "thinking_type",
        ),
        (
            Regex::new(r"(?i)doubao|seed.*pro").unwrap(),
            "thinking_type",
        ),
        (Regex::new(r"(?i)qwen|qwq").unwrap(), "enable_thinking"),
        (Regex::new(r"(?i)gemini").unwrap(), "reasoning_effort"),
        (Regex::new(r"(?i)grok").unwrap(), "reasoning_effort"),
        (Regex::new(r"(?i)longcat").unwrap(), "enable_thinking"),
        (Regex::new(r"(?i)glm").unwrap(), "thinking_type"),
        (
            Regex::new(r"(?i)deepseek-(?:v[4-9]|flash)").unwrap(),
            "thinking_type",
        ),
    ]
});

pub fn is_chat_template_kwargs_engine(models: &[Value]) -> bool {
    for m in models {
        let owner = m
            .get("owned_by")
            .or_else(|| m.get("ownedBy"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if CHAT_TEMPLATE_KWARGS_ENGINES.contains(&owner.as_str()) {
            return true;
        }
    }
    false
}

pub fn detect_thinking_format(models: &[Value], brand: &str) -> String {
    if is_chat_template_kwargs_engine(models) {
        return "chat_template_kwargs".to_owned();
    }
    match brand {
        "claude" | "doubao" | "glm" => return "thinking_type".to_owned(),
        "qwen" => return "enable_thinking".to_owned(),
        "gemini" => return "reasoning_effort".to_owned(),
        _ => {}
    }
    // Preserve insertion order for tie-breaking like Python dict + max().
    let mut order: Vec<&'static str> = Vec::new();
    let mut votes: HashMap<&'static str, usize> = HashMap::new();
    for m in models {
        let mid = m.get("model_id").and_then(Value::as_str).unwrap_or("");
        for (pat, fmt) in THINKING_HINTS.iter() {
            if pat.is_match(mid) {
                if !votes.contains_key(fmt) {
                    order.push(fmt);
                }
                *votes.entry(fmt).or_insert(0) += 1;
                break;
            }
        }
    }
    if let Some(&winner) = order.iter().max_by(|a, b| votes[*a].cmp(&votes[*b])) {
        if winner != "none" {
            return winner.to_owned();
        }
    }
    String::new()
}

// ── Capability Inference ──

static EMBEDDING_PAT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)embed").unwrap());
static RERANKING_PAT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)rerank").unwrap());
static IMAGE_GEN_PAT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(dall-?e|[-_]image|image[-_]|imagen|seedream|cogview|kolors|flux[-_.]?\d|stable-diffusion|sdxl|ideogram|recraft|(?:^|[^a-z0-9])t2i(?:$|[^a-z0-9])|text-to-image)",
    )
    .unwrap()
});
static TRANSCRIPTION_PAT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(whisper|transcri(?:be|ption)|paraformer|sensevoice|speech-to-text|(?:^|[^a-z0-9])asr(?:$|[^a-z]))",
    )
    .unwrap()
});
static TTS_PAT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(tts|text-to-speech|cosyvoice|fish-speech|(?:^|/)speech-\d)").unwrap()
});
static AUDIO_GEN_PAT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(lyria|suno|musicgen|stable-audio|audioldm|riffusion|ace-step|text-to-(?:music|sound)|(?:^|[^a-z0-9])music-\d)",
    )
    .unwrap()
});
static VIDEO_GEN_NO_KLING_PAT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)((?:^|[^a-z0-9])sora(?:$|[^a-z])|(?:^|[^a-z0-9])veo-\d|seedance|hailuo|cogvideo|hunyuan-?video|ltx-?video|vidu|pixverse|(?:^|[^a-z0-9])[ti]2v(?:$|[^a-z0-9])|(?:text|image)-to-video|video-generat)",
    )
    .unwrap()
});
static THINKING_PAT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(think|reason|\bo[1234]-|\bo[1234]\b|ernie-x|glm[-_]?(?:4\.[5-9]|[5-9])|qwen-?3|deepseek-?(?:v[4-9]|flash)|kimi-k3|fable)",
    )
    .unwrap()
});
static VISION_NO_GEMINI_PAT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(vision|vl\b|vlm|gpt-4[.o]|gpt-5|claude.*(opus|sonnet|haiku)|fable|qwen.*(vl|max|plus)|ernie-5\.0|kimi-(?:k2\.[56]|k3)|deepseek-flash|glm-5v)",
    )
    .unwrap()
});
static VIDEO_PAT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)(kimi-k3)").unwrap());

fn matches_word_without_following(haystack: &str, needle: &str, forbidden_after: &str) -> bool {
    for line in haystack.split('\n') {
        let lower = line.to_ascii_lowercase();
        if let Some(pos) = lower.rfind(needle) {
            if !lower[pos + needle.len()..].contains(forbidden_after) {
                return true;
            }
        }
    }
    false
}

fn is_video_gen(model_id: &str) -> bool {
    VIDEO_GEN_NO_KLING_PAT.is_match(model_id)
        || matches_word_without_following(model_id, "kling", "image")
}

pub fn matches_vision(model_id: &str) -> bool {
    VISION_NO_GEMINI_PAT.is_match(model_id)
        || matches_word_without_following(model_id, "gemini", "lite")
}

pub fn task_capability(model_id: &str) -> Option<&'static str> {
    if EMBEDDING_PAT.is_match(model_id) {
        return Some("embedding");
    }
    if RERANKING_PAT.is_match(model_id) {
        return Some("reranking");
    }
    if TRANSCRIPTION_PAT.is_match(model_id) {
        return Some("transcription");
    }
    if TTS_PAT.is_match(model_id) {
        return Some("tts");
    }
    if AUDIO_GEN_PAT.is_match(model_id) {
        return Some("audio_gen");
    }
    if is_video_gen(model_id) {
        return Some("video_gen");
    }
    if IMAGE_GEN_PAT.is_match(model_id) {
        return Some("image_gen");
    }
    None
}

pub fn infer_capabilities(
    model_id: &str,
    model_meta: Option<&Value>,
    pricing_tiers: &[String],
) -> Vec<String> {
    if let Some(meta) = model_meta {
        if let Some(declared) = meta.get("capabilities") {
            if let Some(arr) = declared.as_array() {
                let mut set: BTreeSet<String> = arr
                    .iter()
                    .filter_map(Value::as_str)
                    .map(ToOwned::to_owned)
                    .collect();
                return set.drain_filter_compat();
            }
            if let Some(obj) = declared.as_object() {
                let mut out: BTreeSet<String> = BTreeSet::new();
                for (name, fact) in obj {
                    let supported = fact.as_bool() == Some(true)
                        || fact.as_str() == Some("supported")
                        || fact
                            .as_object()
                            .and_then(|o| o.get("supported"))
                            .and_then(Value::as_bool)
                            == Some(true);
                    if supported {
                        out.insert(name.clone());
                    }
                }
                return out.into_iter().collect();
            }
        }
        let lower = model_id.to_lowercase();
        if let Some(task) = task_capability(&lower) {
            return vec![task.to_owned()];
        }
        return vec!["text".to_owned()];
    }

    let lower = model_id.to_lowercase();
    if let Some(task) = task_capability(&lower) {
        return vec![task.to_owned()];
    }

    let mut caps = BTreeSet::new();
    caps.insert("text".to_owned());
    if matches_vision(&lower) {
        caps.insert("vision".to_owned());
    }
    if VIDEO_PAT.is_match(&lower) {
        caps.insert("video".to_owned());
    }
    if THINKING_PAT.is_match(&lower) {
        caps.insert("thinking".to_owned());
    }
    for tier in pricing_tiers {
        caps.insert(tier.clone());
    }
    caps.into_iter().collect()
}

trait DrainSorted {
    fn drain_filter_compat(&mut self) -> Vec<String>;
}

impl DrainSorted for BTreeSet<String> {
    fn drain_filter_compat(&mut self) -> Vec<String> {
        std::mem::take(self).into_iter().collect()
    }
}

fn has_media_gen_cap(caps: &[String]) -> bool {
    caps.iter()
        .any(|c| matches!(c.as_str(), "image_gen" | "video_gen" | "audio_gen"))
}

pub fn infer_rpm(model_id: &str, capabilities: &[String]) -> i64 {
    let mid = model_id.to_lowercase();
    if capabilities.iter().any(|c| c == "embedding") {
        return 60;
    }
    if has_media_gen_cap(capabilities) {
        return 10;
    }
    if ["nano", "turbo", "free"].iter().any(|x| mid.contains(x)) {
        return 200;
    }
    if ["mini", "small", "haiku", "lite"]
        .iter()
        .any(|x| mid.contains(x))
    {
        return 120;
    }
    if mid.contains("flash") {
        return 100;
    }
    if ["opus", "large", "max", "-pro"]
        .iter()
        .any(|x| mid.contains(x))
    {
        return 30;
    }
    60
}

pub fn infer_cost(
    model_id: &str,
    capabilities: &[String],
    pricing_input: Option<f64>,
    pricing_output: Option<f64>,
) -> f64 {
    if let (Some(inp), Some(out)) = (pricing_input, pricing_output) {
        return (((inp + out) / 2.0 / 1000.0) * 10000.0).round() / 10000.0;
    }
    let mid = model_id.to_lowercase();
    if capabilities.iter().any(|c| c == "embedding") {
        return 0.001;
    }
    if has_media_gen_cap(capabilities) {
        return 0.02;
    }
    if ["nano", "free"].iter().any(|x| mid.contains(x)) {
        return 0.001;
    }
    if ["mini", "small", "lite", "haiku", "turbo"]
        .iter()
        .any(|x| mid.contains(x))
    {
        return 0.002;
    }
    if mid.contains("flash") {
        return 0.003;
    }
    if ["opus", "large", "max"].iter().any(|x| mid.contains(x)) {
        return 0.02;
    }
    0.005
}

/// Normalize provider-declared `supported_endpoints` to catalog face names.
pub fn supported_endpoint_faces(value: &Value) -> Vec<String> {
    let Some(arr) = value.as_array() else {
        return Vec::new();
    };
    let mut faces = BTreeSet::new();
    for raw in arr {
        let Some(s) = raw.as_str() else {
            continue;
        };
        let lower = s.trim().to_ascii_lowercase();
        let segments: Vec<&str> = lower.split('/').filter(|seg| !seg.is_empty()).collect();
        if segments.is_empty() {
            continue;
        }
        if segments.contains(&"systemone") {
            faces.insert("systemone".to_owned());
        } else if segments.contains(&"messages") {
            faces.insert("messages".to_owned());
        } else if segments.contains(&"responses") {
            faces.insert("responses".to_owned());
        } else if segments.contains(&"completions") || segments.contains(&"chat") {
            faces.insert("chat-completions".to_owned());
        } else if segments.iter().any(|seg| {
            matches!(
                *seg,
                "images" | "image" | "image-generation" | "image-generations"
            )
        }) {
            faces.insert("images".to_owned());
        } else if segments.iter().any(|seg| {
            matches!(
                *seg,
                "audio" | "speech" | "transcriptions" | "transcription" | "tts"
            )
        }) {
            faces.insert("audio".to_owned());
        } else if segments
            .iter()
            .any(|seg| matches!(*seg, "embeddings" | "embedding"))
        {
            faces.insert("embeddings".to_owned());
        } else {
            let last = segments[segments.len() - 1];
            let truncated: String = last.chars().take(64).collect();
            faces.insert(truncated);
        }
    }
    faces.into_iter().collect()
}

/// Build the normalized `metadata` dict (with synthesized `inference_profile` when absent)
/// ready for `profile_from_metadata(metadata, source='provider_catalog')`.
pub fn build_catalog_profile_metadata(row: &Value) -> Value {
    let mut metadata = row.clone();
    let mut profile = Map::new();
    if let Some(native) = row.get("capabilities").and_then(Value::as_object) {
        let mut features = Map::new();
        for (name, value) in native {
            let supported = match value {
                Value::Object(obj) => obj.get("supported").and_then(Value::as_bool),
                Value::Bool(b) => Some(*b),
                _ => None,
            };
            if let Some(b) = supported {
                features.insert(
                    name.clone(),
                    Value::String(if b { "supported" } else { "unsupported" }.to_owned()),
                );
            }
        }
        if !features.is_empty() {
            profile.insert("features".into(), Value::Object(features));
        }
        if let Some(thinking) = native.get("thinking").and_then(Value::as_object) {
            if let Some(supported) = thinking.get("supported").and_then(Value::as_bool) {
                let mut reasoning = Map::new();
                reasoning.insert(
                    "support".into(),
                    Value::String(
                        if supported {
                            "supported"
                        } else {
                            "unsupported"
                        }
                        .to_owned(),
                    ),
                );
                if supported {
                    reasoning.insert("wire_format".into(), Value::String("thinking_type".into()));
                    if let Some(types) = thinking.get("types").and_then(Value::as_array) {
                        let has = |t: &str| types.iter().any(|v| v.as_str() == Some(t));
                        if has("adaptive") {
                            reasoning
                                .insert("enabled_type".into(), Value::String("adaptive".into()));
                        } else if has("enabled") {
                            reasoning
                                .insert("enabled_type".into(), Value::String("enabled".into()));
                        }
                    }
                } else {
                    reasoning.insert("wire_format".into(), Value::String("none".into()));
                }
                profile.insert("reasoning".into(), Value::Object(reasoning));
            }
        }
        if let Some(effort) = native.get("effort").and_then(Value::as_object) {
            if effort.get("supported").and_then(Value::as_bool) == Some(true) {
                if let Some(levels) = effort.get("levels").and_then(Value::as_array) {
                    if !levels.is_empty() {
                        let reasoning = profile
                            .entry("reasoning")
                            .or_insert_with(|| Value::Object(Map::new()));
                        if let Some(r_obj) = reasoning.as_object_mut() {
                            r_obj.insert("effort_field".into(), Value::String("effort".into()));
                            r_obj.insert("supported_efforts".into(), Value::Array(levels.clone()));
                        }
                    }
                }
            }
        }
    }
    if !profile.is_empty() {
        if let Some(m_obj) = metadata.as_object_mut() {
            if !m_obj.contains_key("inference_profile") {
                m_obj.insert("inference_profile".into(), Value::Object(profile));
            }
        }
    }
    metadata
}

pub fn build_discovery_headers(
    protocol: &str,
    api_key: &str,
    extra_headers: Option<&Map<String, Value>>,
) -> Map<String, Value> {
    let mut headers = Map::new();
    headers.insert("User-Agent".into(), Value::String("Tofu/1.0".into()));
    if protocol == "anthropic" {
        headers.insert(
            "anthropic-version".into(),
            Value::String("2023-06-01".into()),
        );
        if !api_key.is_empty() {
            headers.insert("x-api-key".into(), Value::String(api_key.to_owned()));
        }
    } else if !api_key.is_empty() {
        headers.insert(
            "Authorization".into(),
            Value::String(format!("Bearer {api_key}")),
        );
    }
    if let Some(extra) = extra_headers {
        for (k, v) in extra {
            headers.insert(k.clone(), v.clone());
        }
    }
    headers
}

/// Extract structural fields from a raw `/models` item (excluding Python-provided
/// `inference_profile`, `capability_profile`, and `MODEL_PRICING` lookup).
pub fn parse_discovered_model_base(model_data: &Value) -> Option<Value> {
    let obj = model_data.as_object()?;
    let model_id = obj.get("id").and_then(Value::as_str)?;
    if model_id.is_empty()
        || model_id.starts_with("system-")
        || model_id.starts_with("ft:")
        || model_id.starts_with("ft-")
    {
        return None;
    }
    let caps = infer_capabilities(model_id, Some(model_data), &[]);
    let rpm = infer_rpm(model_id, &caps);
    let mut entry = Map::new();
    entry.insert("model_id".into(), Value::String(model_id.to_owned()));
    entry.insert("aliases".into(), Value::Array(Vec::new()));
    entry.insert(
        "capabilities".into(),
        Value::Array(caps.into_iter().map(Value::String).collect()),
    );
    entry.insert("rpm".into(), json!(rpm));

    let mut inherited = Vec::new();
    if !matches!(
        obj.get("capabilities"),
        Some(Value::Array(_)) | Some(Value::Object(_))
    ) {
        inherited.push(Value::String("capabilities".into()));
    }
    let context = ["context_window", "context_length"].iter().find_map(|key| {
        let v = obj.get(*key)?;
        // Reject booleans; require positive integer.
        if v.is_boolean() {
            return None;
        }
        v.as_i64().filter(|&n| n > 0)
    });
    match context {
        Some(ctx) => {
            entry.insert("context_window".into(), json!(ctx));
        }
        None => {
            inherited.push(Value::String("context_window".into()));
        }
    }
    entry.insert("inherited_model_fields".into(), Value::Array(inherited));

    if let Some(dt) = obj.get("type").and_then(Value::as_str) {
        let trimmed = dt.trim();
        if !trimmed.is_empty() {
            let t: String = trimmed.chars().take(64).collect();
            entry.insert("declared_type".into(), Value::String(t));
        }
    }
    if let Some(declared_faces) = obj.get("api").and_then(Value::as_object) {
        let mut faces: Vec<String> = declared_faces
            .keys()
            .map(|k| k.chars().take(64).collect())
            .collect();
        faces.sort();
        entry.insert(
            "api_faces".into(),
            Value::Array(faces.into_iter().map(Value::String).collect()),
        );
    } else if let Some(se) = obj.get("supported_endpoints") {
        let faces = supported_endpoint_faces(se);
        if !faces.is_empty() {
            entry.insert(
                "api_faces".into(),
                Value::Array(faces.into_iter().map(Value::String).collect()),
            );
        }
    }
    if let Some(plan) = obj.get("go").and_then(Value::as_object) {
        match plan.get("monthly_usage") {
            Some(Value::Object(usage)) => {
                let mut names: Vec<String> =
                    usage.keys().map(|k| k.chars().take(64).collect()).collect();
                names.sort();
                entry.insert(
                    "included_in_plans".into(),
                    Value::Array(names.into_iter().map(Value::String).collect()),
                );
            }
            Some(Value::Null) => {
                entry.insert("included_in_plans".into(), Value::Array(Vec::new()));
            }
            _ => {}
        }
    }
    if let Some(dn) = obj.get("name").and_then(Value::as_str) {
        let trimmed = dn.trim();
        if !trimmed.is_empty()
            && trimmed.chars().count() <= 240
            && !dn.chars().any(|c| (c as u32) < 32)
        {
            entry.insert("display_name".into(), Value::String(trimmed.to_owned()));
        }
    }
    if let Some(owned_by) = obj.get("owned_by").and_then(Value::as_str) {
        let trimmed = owned_by.trim();
        if !trimmed.is_empty() {
            entry.insert("owned_by".into(), Value::String(trimmed.to_owned()));
        }
    }
    Some(Value::Object(entry))
}

static TOKEN_SPLIT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[-_.\s/]").unwrap());

fn round4(v: f64) -> f64 {
    (v * 10000.0).round() / 10000.0
}

fn parse_f64_or_str(v: Option<&Value>) -> f64 {
    match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
    }
}

/// Match OpenRouter pricing rows against discovered models (exact then token overlap >= 2).
/// Returns `(updated_models, updated_count)`.
pub fn match_openrouter_pricing(models: &[Value], or_models: &[Value]) -> (Vec<Value>, usize) {
    // Preserve insertion order for deterministic tie-breaking like Python dict iteration.
    let mut or_order: Vec<String> = Vec::new();
    let mut or_lookup: HashMap<String, (f64, f64)> = HashMap::new();
    for m in or_models {
        let mid = m.get("id").and_then(Value::as_str).unwrap_or("");
        let pricing = m.get("pricing");
        let pp = parse_f64_or_str(pricing.and_then(|p| p.get("prompt")));
        let cp = parse_f64_or_str(pricing.and_then(|p| p.get("completion")));
        if pp <= 0.0 && cp <= 0.0 {
            continue;
        }
        let data = (round4(pp * 1e6), round4(cp * 1e6));
        let short = mid.rsplit('/').next().unwrap_or(mid).to_lowercase();
        let full = mid.to_lowercase();
        for key in [short, full] {
            if !or_lookup.contains_key(&key) {
                or_order.push(key.clone());
            }
            or_lookup.insert(key, data);
        }
    }

    let mut out = models.to_vec();
    let mut updated = 0usize;
    for model in &mut out {
        let Some(obj) = model.as_object_mut() else {
            continue;
        };
        let mut mid_norm = obj
            .get("model_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_lowercase();
        for prefix in ["aws.", "vertex.", "gcp.", "azure.", "bedrock."] {
            mid_norm = mid_norm.replace(prefix, "");
        }
        let mut matched = or_lookup.get(&mid_norm).copied();
        if matched.is_none() {
            let parts: BTreeSet<&str> = TOKEN_SPLIT
                .split(&mid_norm)
                .filter(|s| !s.is_empty())
                .collect();
            let mut best_score = 0usize;
            for or_key in &or_order {
                let or_parts: BTreeSet<&str> = TOKEN_SPLIT
                    .split(or_key)
                    .filter(|s| !s.is_empty())
                    .collect();
                let overlap = parts.intersection(&or_parts).count();
                if overlap >= 2 && overlap > best_score {
                    best_score = overlap;
                    matched = or_lookup.get(or_key).copied();
                }
            }
        }
        if let Some((inp_1m, out_1m)) = matched {
            obj.insert(
                "pricing".into(),
                json!({
                    "input": round4(inp_1m),
                    "output": round4(out_1m),
                    "currency": "USD",
                    "unit": "per_million_tokens",
                }),
            );
            obj.remove("cost");
            obj.remove("input_price");
            obj.remove("output_price");
            updated += 1;
        }
    }
    (out, updated)
}

pub fn summarize_probe_models(models: &[Value]) -> Value {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for key in [
        "text",
        "thinking",
        "vision",
        "cheap",
        "image_gen",
        "embedding",
    ] {
        counts.insert(key, 0);
    }
    for m in models {
        if let Some(caps) = m.get("capabilities").and_then(Value::as_array) {
            for key in [
                "text",
                "thinking",
                "vision",
                "cheap",
                "image_gen",
                "embedding",
            ] {
                if caps.iter().any(|c| c.as_str() == Some(key)) {
                    *counts.get_mut(key).unwrap() += 1;
                }
            }
        }
    }
    json!({
        "total": models.len(),
        "text": counts["text"],
        "thinking": counts["thinking"],
        "vision": counts["vision"],
        "cheap": counts["cheap"],
        "image_gen": counts["image_gen"],
        "embedding": counts["embedding"],
    })
}

pub const BALANCE_PROBE_TIMEOUT_S: i64 = 5;

fn url_encode_query_component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for &b in raw.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            b' ' => out.push('+'),
            other => {
                out.push('%');
                let hi = other >> 4;
                let lo = other & 0x0f;
                out.push(
                    char::from_digit(hi as u32, 16)
                        .unwrap()
                        .to_ascii_uppercase(),
                );
                out.push(
                    char::from_digit(lo as u32, 16)
                        .unwrap()
                        .to_ascii_uppercase(),
                );
            }
        }
    }
    out
}

/// Validate one HTTP page from `/models` (`discovery/_discover.py::_fetch_models_json`).
pub fn parse_http_page(
    models_url: &str,
    status_ok: bool,
    status_code: i64,
    text_preview: &str,
    body_json: Option<&Value>,
    json_error: Option<&str>,
    quiet_not_found: bool,
) -> Value {
    if !status_ok {
        let level = if quiet_not_found && status_code == 404 {
            "debug"
        } else {
            "warning"
        };
        let preview: String = text_preview.chars().take(500).collect();
        return json!({
            "ok": false,
            "err": format!("http-{status_code}"),
            "log_level": level,
            "log_message": format!("[Discovery] GET {models_url} returned HTTP {status_code}: {preview}"),
        });
    }
    if let Some(err) = json_error.filter(|s| !s.is_empty()) {
        return json!({
            "ok": false,
            "err": "bad-json",
            "log_level": "warning",
            "log_message": format!("[Discovery] Invalid JSON response from {models_url}: {err}"),
        });
    }
    let Some(body) = body_json else {
        return json!({
            "ok": false,
            "err": "bad-json",
            "log_level": "warning",
            "log_message": format!("[Discovery] Unexpected format from {models_url}: data is NoneType, not list"),
        });
    };
    let Some(obj) = body.as_object() else {
        let tname = match body {
            Value::Null => "NoneType",
            Value::Bool(_) => "bool",
            Value::Number(_) => "number",
            Value::String(_) => "str",
            Value::Array(_) => "list",
            Value::Object(_) => "dict",
        };
        return json!({
            "ok": false,
            "err": "bad-json",
            "log_level": "warning",
            "log_message": format!("[Discovery] Unexpected format from {models_url}: data is {tname}, not list"),
        });
    };
    let Some(data_arr) = obj.get("data").and_then(Value::as_array) else {
        let tname = match obj.get("data") {
            None | Some(Value::Null) => "NoneType",
            Some(Value::Bool(_)) => "bool",
            Some(Value::Number(_)) => "number",
            Some(Value::String(_)) => "str",
            Some(Value::Array(_)) => "list",
            Some(Value::Object(_)) => "dict",
        };
        return json!({
            "ok": false,
            "err": "bad-json",
            "log_level": "warning",
            "log_message": format!("[Discovery] Unexpected format from {models_url}: data is {tname}, not list"),
        });
    };
    let routine_level = if quiet_not_found { "debug" } else { "info" };
    json!({
        "ok": true,
        "err": Value::Null,
        "data": data_arr,
        "has_more": obj.get("has_more").and_then(Value::as_bool).unwrap_or(false),
        "last_id": obj.get("last_id").cloned().unwrap_or(Value::Null),
        "log_level": routine_level,
        "log_message": format!("[Discovery] Received {} models from API", data_arr.len()),
    })
}

/// Plan Anthropic `/models` cursor pagination (`discovery/_discover.py`).
pub fn plan_next_page(
    protocol: &str,
    models_url: &str,
    has_more: bool,
    last_id: &Value,
    seen_cursors: &[String],
    accumulated_count: usize,
    page_index: usize,
) -> Value {
    if accumulated_count > 2000 {
        return json!({"action": "abort"});
    }
    if protocol != "anthropic" || !has_more {
        return json!({"action": "done"});
    }
    if page_index >= 9 {
        return json!({"action": "abort"});
    }
    let Some(cursor) = last_id.as_str() else {
        return json!({"action": "abort"});
    };
    if cursor.is_empty() || cursor.chars().count() > 256 || seen_cursors.iter().any(|c| c == cursor)
    {
        return json!({"action": "abort"});
    }
    let sep = if models_url.contains('?') { '&' } else { '?' };
    let encoded = url_encode_query_component(cursor);
    json!({
        "action": "fetch",
        "cursor": cursor,
        "page_url": format!("{models_url}{sep}after_id={encoded}"),
    })
}

/// Sort discovered models by `(kind_order, model_id)` and compute summary counts & log text.
pub fn finalize_models(models: &[Value], kind_order: &[String], model_kinds: &[String]) -> Value {
    let rank_of = |kind: &str| -> usize {
        kind_order
            .iter()
            .position(|k| k == kind)
            .unwrap_or(kind_order.len())
    };
    let mut pairs: Vec<(usize, String, Value, String)> = models
        .iter()
        .enumerate()
        .map(|(i, m)| {
            let kind = model_kinds.get(i).cloned().unwrap_or_default();
            let mid = m
                .get("model_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            (rank_of(&kind), mid, m.clone(), kind)
        })
        .collect();
    pairs.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    let mut sorted_models = Vec::with_capacity(pairs.len());
    let mut n_cheap = 0usize;
    let mut per_kind: BTreeMap<String, usize> = BTreeMap::new();
    for (_, _, m, kind) in pairs {
        if m.get("capabilities")
            .and_then(Value::as_array)
            .is_some_and(|a| a.iter().any(|c| c.as_str() == Some("cheap")))
        {
            n_cheap += 1;
        }
        *per_kind.entry(kind).or_insert(0) += 1;
        sorted_models.push(m);
    }

    let mut kind_items: Vec<(usize, String, usize)> = per_kind
        .iter()
        .map(|(k, &c)| (rank_of(k), k.clone(), c))
        .collect();
    kind_items.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let breakdown = kind_items
        .iter()
        .map(|(_, k, c)| format!("{k}={c}"))
        .collect::<Vec<_>>()
        .join(", ");

    let log_message = format!(
        "[Discovery] {} usable models ({} cheap) by kind: {}",
        sorted_models.len(),
        n_cheap,
        breakdown
    );
    json!({
        "models": sorted_models,
        "n_cheap": n_cheap,
        "per_kind": per_kind,
        "log_message": log_message,
    })
}

/// Build the origin, headers, timeout, and probe URLs for `_probe_balance_url`.
pub fn balance_plan(base_url: &str, api_key: &str) -> Value {
    let origin = crate::url::origin_of(base_url.trim_end_matches('/'));
    let urls: Vec<String> = BALANCE_PROBE_PATHS
        .iter()
        .map(|p| format!("{origin}{p}"))
        .collect();
    json!({
        "origin": origin,
        "urls": urls,
        "headers": {
            "Authorization": format!("Bearer {api_key}"),
            "User-Agent": "Tofu/1.0",
        },
        "timeout": BALANCE_PROBE_TIMEOUT_S,
    })
}

/// Assemble the final `probe_provider` result dict (`discovery/_probe.py`).
#[allow(clippy::too_many_arguments)]
pub fn build_probe_result(
    base_url: &str,
    effective_base: &str,
    brand: &str,
    name: &str,
    is_local: bool,
    force_local: bool,
    models: &[Value],
    balance_url: &str,
) -> Value {
    let mut final_brand = brand.to_owned();
    let mut final_name = name.to_owned();
    if force_local && final_brand != "local" {
        final_brand = "local".to_owned();
        if !final_name.to_ascii_lowercase().starts_with("local") {
            final_name = format!("Local {final_name}");
        }
    }
    let final_base = if !effective_base.is_empty() {
        effective_base
    } else {
        base_url
    };
    if models.is_empty() {
        return json!({
            "ok": false,
            "error": format!("在 {final_base} 未发现任何模型。请检查 API 地址和密钥是否正确。"),
            "brand": final_brand,
            "name": final_name,
            "base_url": final_base,
            "is_local": is_local,
        });
    }
    let thinking_format = detect_thinking_format(models, &final_brand);
    let summary = summarize_probe_models(models);
    json!({
        "ok": true,
        "brand": final_brand,
        "name": final_name,
        "base_url": final_base,
        "is_local": is_local,
        "models": models,
        "balance_url": balance_url,
        "thinking_format": thinking_format,
        "summary": summary,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn brand_detection_matches_known_local_ip_and_fallback() {
        assert_eq!(
            detect_brand("https://api.deepseek.com/v1", &[]),
            ("deepseek".into(), "DeepSeek".into())
        );
        assert_eq!(
            detect_brand("http://127.0.0.1:8000/v1", &[]),
            ("local".into(), "Local 127.0.0.1:8000".into())
        );
        assert_eq!(
            detect_brand("http://100.64.0.5:8080/v1", &[]),
            ("generic".into(), "100.64.0.5:8080".into())
        );
        assert_eq!(
            detect_brand("https://my-llm-proxy.example.com/v1", &[]),
            ("generic".into(), "My Llm Proxy".into())
        );
        assert_eq!(
            detect_brand("", &[]),
            ("generic".into(), "Custom Provider".into())
        );
    }

    #[test]
    fn thinking_format_precedence() {
        let sglang_models = vec![json!({"model_id": "qwen3-max", "owned_by": "sglang"})];
        assert_eq!(
            detect_thinking_format(&sglang_models, "qwen"),
            "chat_template_kwargs"
        );
        let qwen_models = vec![json!({"model_id": "qwen3-max"})];
        assert_eq!(
            detect_thinking_format(&qwen_models, "qwen"),
            "enable_thinking"
        );
        assert_eq!(
            detect_thinking_format(&[json!({"model_id": "deepseek-flash"})], "generic"),
            "thinking_type"
        );
    }

    #[test]
    fn vision_and_video_lookahead_semantics() {
        assert!(matches_vision("gemini-2.5-flash"));
        assert!(!matches_vision("gemini-2.0-flash-lite"));
        assert_eq!(task_capability("kling-v2"), Some("video_gen"));
        assert_eq!(task_capability("kling-image-gen"), Some("image_gen"));
        assert_eq!(task_capability("whisper-large-v3"), Some("transcription"));
        assert_eq!(task_capability("speech-2.5-hd"), Some("tts"));
    }

    #[test]
    fn openrouter_pricing_matching_works() {
        let models = vec![json!({"model_id": "aws.claude-sonnet-4-6", "cost": 0.015})];
        let or_models = vec![json!({
            "id": "anthropic/claude-sonnet-4-6",
            "pricing": {"prompt": "0.000003", "completion": "0.000015"}
        })];
        let (out, updated) = match_openrouter_pricing(&models, &or_models);
        assert_eq!(updated, 1);
        assert_eq!(out[0]["pricing"]["input"], json!(3.0));
        assert_eq!(out[0]["pricing"]["output"], json!(15.0));
        assert!(out[0].get("cost").is_none());
    }
}
