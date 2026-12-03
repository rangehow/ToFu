//! Pure creator-family taxonomy tables (authoritative offline identity data).

use serde_json::{Map, Value};

pub const CREATOR_PROVIDERS: &[(&str, &[&str])] = &[
    ("openai", &["openai", "azure"]),
    ("anthropic", &["anthropic"]),
    ("google", &["google", "google-vertex"]),
    ("deepseek", &["deepseek"]),
    ("moonshot", &["moonshotai", "moonshotai-cn"]),
    ("zhipu", &["zai", "zhipuai"]),
    ("minimax", &["minimax", "minimax-cn"]),
    ("bytedance", &["volcengine"]),
    ("meituan", &["longcat"]),
    ("tencent", &["hunyuan", "tencent"]),
    ("alibaba", &["alibaba", "alibaba-cn"]),
    ("meta", &["meta", "llama"]),
    ("mistral", &["mistral"]),
    ("xai", &["xai"]),
    ("stepfun", &["stepfun", "stepfun-ai"]),
    ("cohere", &["cohere"]),
    ("nvidia", &["nvidia"]),
    ("microsoft", &["azure"]),
    ("amazon", &["nova", "amazon-bedrock"]),
    ("perplexity", &["perplexity"]),
    ("xiaomi", &["xiaomi"]),
    ("bailing", &["bailing"]),
    ("openbmb", &["openbmb"]),
];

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
    ("thinkingmachines", &["inkling"]),
    ("openbmb", &["minicpm"]),
];

fn table_to_value(entries: &[(&str, &[&str])]) -> Value {
    let mut map = Map::with_capacity(entries.len());
    for &(family, items) in entries {
        let arr = items.iter().map(|&s| Value::String(s.to_owned())).collect();
        map.insert(family.to_owned(), Value::Array(arr));
    }
    Value::Object(map)
}

pub fn creator_providers_for(family: &str) -> Option<&'static [&'static str]> {
    CREATOR_PROVIDERS
        .iter()
        .find_map(|&(f, providers)| (f == family).then_some(providers))
}

pub fn tables_json() -> Value {
    let mut root = Map::with_capacity(3);
    root.insert(
        "creator_providers".to_owned(),
        table_to_value(CREATOR_PROVIDERS),
    );
    root.insert(
        "family_brand_keys".to_owned(),
        table_to_value(FAMILY_BRAND_KEYS),
    );
    root.insert(
        "family_id_prefixes".to_owned(),
        table_to_value(FAMILY_ID_PREFIXES),
    );
    Value::Object(root)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tables_have_expected_counts_and_order() {
        assert_eq!(CREATOR_PROVIDERS.len(), 23);
        assert_eq!(FAMILY_BRAND_KEYS.len(), 24);
        assert_eq!(FAMILY_ID_PREFIXES.len(), 24);
        assert_eq!(
            creator_providers_for("amazon"),
            Some(&["nova", "amazon-bedrock"][..])
        );
        assert_eq!(creator_providers_for("thinkingmachines"), None);
        let val = tables_json();
        assert_eq!(val["creator_providers"]["openai"][0], "openai");
        assert_eq!(val["family_brand_keys"]["thinkingmachines"][2], "inkling");
        assert_eq!(val["family_id_prefixes"]["tencent"][1], "hy");
    }
}
