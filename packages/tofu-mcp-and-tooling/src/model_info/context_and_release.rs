//! Static context profiles, release-date knowledge, display folds, and learned-limit utilities.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use indexmap::IndexMap;
use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::error::RpcResult;
use crate::model_info::family::{
    claude_line_version, deepseek_line_version, is_deepseek, is_official_gpt56_model,
};
use crate::model_info::ModelInfoState;

const MAX_LEARNED_MODEL_LIMIT: i64 = 1_000_000;

const EXACT_CONTEXT_RULES: &[(&str, i64, &str)] = &[
    ("kimi-k3.1", 1_048_576, "vendor_official"),
    ("kimi-k3", 1_000_000, "repository_verified"),
    ("gpt-5.5", 1_050_000, "vendor_official"),
    ("gpt-5.4-mini", 400_000, "vendor_official"),
    ("gpt-5.4", 1_000_000, "vendor_official"),
    ("gpt-5.3-codex-spark", 128_000, "vendor_official"),
    ("gemini-4-argon", 1_048_576, "vendor_official"),
    ("gemini-4-carbon", 1_048_576, "vendor_official"),
    ("gemini-4-hydrogen", 1_048_576, "vendor_official"),
    ("gemini-omni-1.2-flash", 131_072, "vendor_official"),
    ("gemini-omni-1.1-flash", 131_072, "vendor_official"),
    ("gemini-3.5-flash-lite", 1_000_000, "vendor_official"),
    ("gemini-3.5-flash", 1_000_000, "vendor_official"),
    ("gemini-3.6-flash", 1_000_000, "vendor_official"),
    ("gemini-3.7-flash", 1_000_000, "vendor_official"),
    ("gemini-3.8-flash", 1_000_000, "vendor_official"),
    ("glm-5.1", 200_000, "vendor_official"),
    ("glm-5.2", 1_000_000, "vendor_official"),
    ("claude-opus-5.5", 1_000_000, "vendor_official"),
    ("claude-opus-5-5", 1_000_000, "vendor_official"),
    ("mistral-large-4-0", 1_000_000, "vendor_official"),
    ("step-5-preview", 1_000_000, "vendor_official"),
    ("grok-4.7", 500_000, "vendor_official"),
    ("grok-4.6", 500_000, "vendor_official"),
    ("glm-5.3", 1_000_000, "vendor_official"),
    ("glm-5v-turbo", 200_000, "vendor_official"),
    ("hy3-preview", 256_000, "vendor_official"),
    ("hy4-preview", 1_000_000, "vendor_official"),
    ("hy4", 1_000_000, "vendor_official"),
    ("longcat-2.0", 1_000_000, "vendor_official"),
    ("longcat-2.5", 1_048_576, "vendor_official"),
    ("qwen3.8-omni-flash", 1_000_000, "vendor_official"),
    ("qwen3.8-27b", 1_000_000, "vendor_official"),
    ("mimo-v2.6", 1_000_000, "vendor_official"),
    ("muse-spark-1.3", 1_048_576, "vendor_official"),
    ("muse-ember-1.0", 1_048_576, "vendor_official"),
    ("inkling-2-small", 1_048_576, "vendor_official"),
    ("text-embedding-3", 8_191, "vendor_official"),
    ("text-embedding-v4", 8_192, "vendor_official"),
];

const ESTIMATE_CONTEXT_RULES: &[(&str, i64, &str)] = &[
    ("gpt-5.6-sol-wm", 1_050_000, "family_estimate"),
    ("longcat-flash-thinking", 128_000, "family_estimate"),
    ("longcat-flash-omni", 128_000, "family_estimate"),
    ("gpt-4o", 128_000, "family_estimate"),
    ("gpt-4", 128_000, "family_estimate"),
    ("o1", 200_000, "family_estimate"),
    ("o3", 200_000, "family_estimate"),
    ("o4", 200_000, "family_estimate"),
    ("gemini", 1_000_000, "family_estimate"),
    ("qwen", 128_000, "family_estimate"),
    ("deepseek", 128_000, "family_estimate"),
    ("doubao", 128_000, "family_estimate"),
    ("minimax", 1_000_000, "family_estimate"),
];

const RELEASE_RULES: &[(&str, &str)] = &[
    // Anthropic
    ("claude-opus-5-5", "2026-09-22"),
    ("claude-sonnet-5-5", "2026-09-28"),
    ("claude-haiku-5-5", "2026-10-07"),
    ("claude-opus-5", "2026-08"),
    ("fable-5-2", "2026-11-09"),
    ("fable-5-1", "2026-09-01"),
    ("claude-fable-5", "2026-08"),
    ("claude-opus-4-8", "2026-08"),
    ("claude-opus-4-7", "2026-07"),
    ("claude-opus-4-6", "2026-05"),
    ("claude-sonnet-4-6", "2026-04"),
    ("claude-haiku-4-5", "2026-02"),
    // OpenAI
    ("gpt-6-2-astra", "2026-11-17"),
    ("gpt-6-2-sol", "2026-11-17"),
    ("gpt-6-1-sol", "2026-09-29"),
    ("gpt-6-1-terra", "2026-10-26"),
    ("gpt-6-sol", "2026-09-22"),
    ("gpt-6-luna", "2026-09-22"),
    ("gpt-6-astra", "2026-09-03"),
    ("gpt-5-6-sol", "2026-08"),
    ("gpt-5-6-terra", "2026-08"),
    ("gpt-5-6-luna", "2026-08"),
    ("gpt-5-6", "2026-08"),
    ("gpt-5-5", "2026-04-24"),
    ("gpt-5-4-mini", "2026-05"),
    ("gpt-5-4", "2026-05"),
    ("gpt-5-3-codex-spark", "2026-03"),
    ("gpt-4-1", "2025-04"),
    ("gpt-image-2-5", "2026-09-08"),
    ("gpt-image-2", "2026-04"),
    ("gpt-image-1-5", "2025-12"),
    ("gpt-image-1-mini", "2025-10-06"),
    ("gpt-4o-mini-transcribe-2025-03-20", "2025-03-20"),
    ("gpt-4o-mini-transcribe", "2025-12-15"),
    ("gpt-4o-mini-tts-2025-03-20", "2025-03-20"),
    ("gpt-4o-mini-tts", "2025-12-15"),
    ("gpt-4o-transcribe", "2025-03-20"),
    ("text-embedding-3", "2024-01"),
    // Google
    ("gemini-4-argon", "2026-10"),
    ("gemini-4-carbon", "2026-11-10"),
    ("gemini-4-hydrogen", "2026-11-12"),
    ("gemini-3-8-flash-lite-tts", "2026-09-22"),
    ("gemini-3-8-flash-tts", "2026-09-22"),
    ("gemini-3-8-flash", "2026-09"),
    ("gemini-3-7-flash", "2026-08"),
    ("gemini-3-6-flash", "2026-06"),
    ("gemini-3-5-flash-lite", "2026-05"),
    ("gemini-3-5-flash", "2026-05"),
    ("gemini-3-1-flash-lite-preview", "2026-02"),
    ("gemini-3-1-flash-image-preview", "2026-03"),
    ("gemini-3-1-pro-preview", "2026-02"),
    ("gemini-3-pro-image-preview", "2026-01"),
    ("gemini-3-flash-preview", "2025-12"),
    ("gemini-2-5-flash-image", "2025-08"),
    ("gemini-3-1-flash-image", "2026-05-28"),
    ("gemini-3-pro-image", "2026-05-28"),
    ("gemini-3-1-flash-lite-image", "2026-06"),
    ("gemini-nano-banana-2-1", "2026-10-06"),
    ("gemini-omni-1-2-flash", "2026-11-05"),
    ("gemini-omni-1-1-flash", "2026-08-27"),
    ("lyria-3-clip-preview", "2026-03-25"),
    ("lyria-3-pro-preview", "2026-03-25"),
    ("lyria-3-5", "2026-09-03"),
    ("veo-3-1-lite-generate-001", "2026-04-02"),
    ("veo-3-1-fast-generate-001", "2025-11-17"),
    ("veo-3-1-generate-001", "2025-11-17"),
    ("gemini-2-5-pro", "2025-06"),
    ("gemini-2-5-flash", "2025-06"),
    // DeepSeek
    ("deepseek-v4-1-flash-1017", "2026-10-17"),
    ("deepseek-v4-1-flash", "2026-09-10"),
    ("deepseek-flash", "2026-09-10"),
    ("deepseek-v4-pro-0813", "2026-08-12"),
    ("deepseek-v4-pro", "2026-05"),
    ("deepseek-v4-flash", "2026-05"),
    ("deepseek-v3-2", "2025-09"),
    // Zhipu GLM
    ("glm-5-3-flash", "2026-08"),
    ("glm-5-3", "2026-08"),
    ("glm-5-2", "2026-06"),
    ("glm-5-1", "2026-04"),
    ("glm-5v-turbo", "2026-05"),
    // Moonshot Kimi
    ("kimi-k2-7-code", "2026-06"),
    ("kimi-k3-1", "2026-10-23"),
    ("kimi-k3", "2026-07"),
    ("kimi-k2-6", "2026-03"),
    ("kimi-k2-thinking", "2025-11"),
    // Alibaba Qwen
    ("qwen4-max", "2026-11-16"),
    ("qwen3-8-omni-flash", "2026-09-18"),
    ("qwen3-8-27b", "2026-08-17"),
    ("qwen3-8-max", "2026-08"),
    ("qwen3-8-flash", "2026-08"),
    ("qwen3-7-plus", "2026-05"),
    ("qwen3-5-plus", "2026-03"),
    ("qwen3-max", "2025-09"),
    ("qwen-plus", "2025-07"),
    ("qwen-flash", "2025-08"),
    ("text-embedding-v4", "2025-10"),
    // MiniMax / Xiaomi
    ("mimo-v2-6", "2026-09-22"),
    ("minimax-m3-1-flash", "2026-10-19"),
    ("minimax-m3-1", "2026-10"),
    ("minimax-m3", "2026-06"),
    ("minimax-m2-7", "2026-03"),
    ("minimax-m2-5", "2025-12"),
    // Doubao
    ("doubao-seed-asr-2-0", "2026-02"),
    ("doubao-seed-2-1", "2026-06"),
    ("doubao-seed-2-0", "2026-02"),
    // Hunyuan
    ("hy4-preview", "2026-08-28"),
    ("hy4", "2026-11-04"),
    ("hy3-preview", "2026-04"),
    ("hy3", "2026-07-06"),
    // LongCat
    ("longcat-2-5-preview", "2026-09-25"),
    ("longcat-2-5", "2026-11-02"),
    ("longcat-2-0", "2026-06"),
    ("longcat-flash-omni-2603", "2026-03"),
    ("longcat-flash-thinking-2601", "2026-01"),
    // Meta
    ("muse-spark-1-3", "2026-09-02"),
    ("muse-spark-1-2", "2026-08-05"),
    ("muse-ember-1-0", "2026-11-09"),
    // StepFun / Mistral / Thinking Machines / xAI
    ("step-5-preview", "2026-09-20"),
    ("mistral-large-4-0", "2026-10-06"),
    ("inkling-2-small", "2026-11-05"),
    ("grok-4-7", "2026-09-21"),
    ("grok-4-6", "2026-08"),
    ("grok-4-20-multi-agent", "2026-03"),
    ("grok-4-20", "2026-06"),
    ("grok-4-1-mini", "2026-04"),
];

fn canon_id(model: &str) -> String {
    let low = model.to_lowercase();
    let chars: Vec<char> = low.chars().collect();
    let mut out = String::with_capacity(low.len());
    for i in 0..chars.len() {
        let ch = chars[i];
        if matches!(ch, '-' | '_' | '.')
            && i > 0
            && i + 1 < chars.len()
            && chars[i - 1].is_ascii_digit()
            && chars[i + 1].is_ascii_digit()
        {
            out.push('.');
        } else {
            out.push(ch);
        }
    }
    out
}

fn sep_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[-_.:]+").expect("static regex"))
}

fn gw_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(?:aws|vertex|azure|us\.anthropic)\.").expect("static regex"))
}

fn ver_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-z]{0,2}\d+(?:\.\d+)*[a-z]?$").expect("static regex"))
}

fn digits_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\d+").expect("static regex"))
}

fn exact_context_rules_canon() -> &'static Vec<(String, i64, &'static str)> {
    static RULES: OnceLock<Vec<(String, i64, &'static str)>> = OnceLock::new();
    RULES.get_or_init(|| {
        EXACT_CONTEXT_RULES
            .iter()
            .map(|&(n, w, s)| (canon_id(n), w, s))
            .collect()
    })
}

fn estimate_context_rules_canon() -> &'static Vec<(String, i64, &'static str)> {
    static RULES: OnceLock<Vec<(String, i64, &'static str)>> = OnceLock::new();
    RULES.get_or_init(|| {
        ESTIMATE_CONTEXT_RULES
            .iter()
            .map(|&(n, w, s)| (canon_id(n), w, s))
            .collect()
    })
}

pub fn op_static_context_profile(state: &ModelInfoState, payload: &Value) -> RpcResult<Value> {
    let raw = payload.get("model").and_then(Value::as_str).unwrap_or("");
    let name = raw.to_lowercase();
    if name.is_empty() {
        return Ok(json!({"window": Value::Null, "source": "unknown", "exact": false}));
    }
    if is_official_gpt56_model(state, &name) {
        let win = if state.gpt56_loaded {
            state.gpt56_context_window
        } else {
            1_050_000
        };
        return Ok(json!({"window": win, "source": "openai_official", "exact": true}));
    }
    for (line, floor) in [
        ("opus", (4, 6)),
        ("sonnet", (4, 6)),
        ("fable", (5, 0)),
        ("haiku", (5, 5)),
    ] {
        if let Some(v) = claude_line_version(raw, line) {
            if v >= floor {
                return Ok(
                    json!({"window": 1_000_000, "source": "repository_verified", "exact": true}),
                );
            }
        }
    }
    if name.contains("claude") {
        return Ok(json!({"window": 200_000, "source": "family_estimate", "exact": false}));
    }

    let folded = canon_id(&name);
    if is_deepseek(&folded) {
        let tokens: Vec<&str> = sep_re().split(&folded).collect();
        let gen = deepseek_line_version(&folded);
        for (tier, floor, window, source) in [
            ("flash", (4, 0), 1_000_000i64, "vendor_official"),
            ("pro", (4, 0), 1_000_000i64, "repository_verified"),
        ] {
            if !tokens.contains(&tier) {
                continue;
            }
            match gen {
                None => {
                    if tokens.get(1).copied() == Some(tier) {
                        return Ok(json!({"window": window, "source": source, "exact": true}));
                    }
                }
                Some(g) if g >= floor => {
                    return Ok(json!({"window": window, "source": source, "exact": true}));
                }
                _ => {}
            }
        }
    }

    for (needle, window, source) in exact_context_rules_canon() {
        if folded.contains(needle.as_str()) {
            return Ok(json!({"window": *window, "source": *source, "exact": true}));
        }
    }
    if folded.contains("gemini-3.5")
        || folded.contains("gemini-3.6")
        || folded.contains("gemini-3.7")
        || folded.contains("gemini-3.8")
    {
        return Ok(json!({"window": Value::Null, "source": "unknown", "exact": false}));
    }
    for (needle, window, source) in estimate_context_rules_canon() {
        if folded.contains(needle.as_str()) {
            return Ok(json!({"window": *window, "source": *source, "exact": false}));
        }
    }
    Ok(json!({"window": Value::Null, "source": "unknown", "exact": false}))
}

pub fn op_release_rules() -> RpcResult<Value> {
    let rows: Vec<Value> = RELEASE_RULES.iter().map(|(n, d)| json!([n, d])).collect();
    Ok(Value::Array(rows))
}

pub fn op_release_date(payload: &Value) -> RpcResult<Value> {
    let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
    let folded = model.trim().to_lowercase().replace('.', "-");
    if folded.is_empty() {
        return Ok(Value::Null);
    }
    for &(needle, date) in RELEASE_RULES {
        if folded.contains(needle) {
            return Ok(Value::String(date.to_owned()));
        }
    }
    Ok(Value::Null)
}

pub fn family_key(model_id: &str) -> String {
    let mut m = model_id.trim().to_lowercase();
    if m.is_empty() {
        return String::new();
    }
    m = gw_re().replace(&m, "").into_owned();
    let mut kept: Vec<&str> = sep_re()
        .split(&m)
        .filter(|t| !t.is_empty() && !ver_re().is_match(t))
        .collect();
    while kept.len() > 1 && matches!(kept.last().copied(), Some("preview" | "beta" | "alpha")) {
        kept.pop();
    }
    if kept.is_empty() {
        m
    } else {
        kept.join("-")
    }
}

pub fn version_tuple(model_id: &str) -> Vec<u64> {
    digits_re()
        .find_iter(model_id)
        .filter_map(|m| m.as_str().parse::<u64>().ok())
        .collect()
}

fn fold_signature(entry: &Map<String, Value>) -> (Vec<String>, bool) {
    let mut caps: Vec<String> = entry
        .get("capabilities")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
        .map(|arr| {
            arr.iter()
                .map(|v| match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                })
                .collect()
        })
        .unwrap_or_else(|| vec!["text".to_owned()]);
    caps.sort();
    let thinking = entry
        .get("thinking_default")
        .map(|v| match v {
            Value::Null | Value::Bool(false) => false,
            Value::Number(n) => n.as_f64().unwrap_or(0.0) != 0.0,
            Value::String(s) => !s.is_empty(),
            Value::Array(a) => !a.is_empty(),
            Value::Object(m) => !m.is_empty(),
            Value::Bool(true) => true,
        })
        .unwrap_or(false);
    (caps, thinking)
}

pub fn op_family_key(payload: &Value) -> RpcResult<Value> {
    let mid = payload
        .get("model_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    Ok(Value::String(family_key(mid)))
}

pub fn op_version_tuple(payload: &Value) -> RpcResult<Value> {
    let mid = payload
        .get("model_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    Ok(json!(version_tuple(mid)))
}

pub fn op_fold_signature(payload: &Value) -> RpcResult<Value> {
    let entry = payload
        .get("entry")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let (caps, thinking) = fold_signature(&entry);
    Ok(json!([caps, thinking]))
}

pub fn op_build_fold_index(payload: &Value) -> RpcResult<Value> {
    let models = payload
        .get("models")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let alias_map: HashMap<String, HashSet<String>> = payload
        .get("alias_map")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .map(|(k, v)| {
                    let s: HashSet<String> = v
                        .as_array()
                        .map(|a| {
                            a.iter()
                                .filter_map(Value::as_str)
                                .map(str::to_owned)
                                .collect()
                        })
                        .unwrap_or_default();
                    (k.clone(), s)
                })
                .collect()
        })
        .unwrap_or_default();

    type IndexedEntry<'a> = (usize, &'a Map<String, Value>);
    let custom_sigs = payload.get("signatures").and_then(Value::as_array);
    let mut by_scope: IndexMap<String, Vec<IndexedEntry<'_>>> = IndexMap::new();
    for (idx, entry) in models.iter().enumerate() {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let mid = obj
            .get("model_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let scope = obj
            .get("scope")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if mid.is_empty() || scope.is_empty() {
            continue;
        }
        by_scope
            .entry(scope.to_owned())
            .or_default()
            .push((idx, obj));
    }

    let mut out: Map<String, Value> = Map::new();

    for (scope, entries) in &by_scope {
        let mut id_sets: HashMap<String, HashSet<String>> = HashMap::new();
        for &(_, e) in entries {
            let mid = e.get("model_id").and_then(Value::as_str).unwrap_or("");
            let mut ids: HashSet<String> = e
                .get("routing")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            ids.insert(mid.to_owned());
            if let Some(aliases) = alias_map.get(mid) {
                ids.extend(aliases.iter().cloned());
            }
            id_sets.insert(mid.to_owned(), ids);
        }

        let mut parents: HashMap<String, String> = entries
            .iter()
            .filter_map(|&(_, e)| e.get("model_id").and_then(Value::as_str))
            .map(|m| (m.to_owned(), m.to_owned()))
            .collect();

        fn find(parents: &mut HashMap<String, String>, x: &str) -> String {
            let mut cur = x.to_owned();
            while parents.get(&cur).map(String::as_str) != Some(cur.as_str()) {
                let p = parents[&cur].clone();
                let gp = parents[&p].clone();
                parents.insert(cur.clone(), gp.clone());
                cur = gp;
            }
            cur
        }

        let mut by_sig: IndexMap<String, Vec<String>> = IndexMap::new();
        for &(idx, e) in entries {
            let mid = e
                .get("model_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let sig_key = if let Some(cs) = custom_sigs.and_then(|arr| arr.get(idx)) {
                serde_json::to_string(cs).unwrap_or_default()
            } else {
                let (caps, thinking) = fold_signature(e);
                serde_json::to_string(&json!([caps, thinking])).unwrap_or_default()
            };
            by_sig.entry(sig_key).or_default().push(mid);
        }
        for mids in by_sig.values() {
            for i in 0..mids.len() {
                for j in (i + 1)..mids.len() {
                    if !id_sets[&mids[i]].is_disjoint(&id_sets[&mids[j]]) {
                        let ra = find(&mut parents, &mids[i]);
                        let rb = find(&mut parents, &mids[j]);
                        if ra != rb {
                            parents.insert(ra, rb);
                        }
                    }
                }
            }
        }

        let mut groups: IndexMap<String, Vec<&Map<String, Value>>> = IndexMap::new();
        for &(_, e) in entries {
            let mid = e.get("model_id").and_then(Value::as_str).unwrap_or("");
            let root = find(&mut parents, mid);
            groups.entry(root).or_default().push(e);
        }

        let mut alias_mirror: HashSet<String> = HashSet::new();
        for members in groups.values() {
            if members.len() < 2 {
                continue;
            }
            let mut sorted_ids: Vec<&str> = members
                .iter()
                .filter_map(|m| m.get("model_id").and_then(Value::as_str))
                .collect();
            sorted_ids.sort_by_key(|s| s.to_lowercase());

            let mut best_id = sorted_ids[0];
            let mut best_rank: (i32, usize, isize) = (-1, 0, isize::MIN);
            for &mid in &sorted_ids {
                let explicit = members
                    .iter()
                    .find(|e| e.get("model_id").and_then(Value::as_str) == Some(mid))
                    .and_then(|e| e.get("explicit_pool"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let absorbs = members
                    .iter()
                    .filter_map(|o| o.get("model_id").and_then(Value::as_str))
                    .filter(|&other| {
                        other != mid && id_sets.get(mid).map(|s| s.contains(other)).unwrap_or(false)
                    })
                    .count();
                let rank = (
                    if explicit { 1 } else { 0 },
                    absorbs,
                    -(mid.chars().count() as isize),
                );
                if rank > best_rank {
                    best_rank = rank;
                    best_id = mid;
                }
            }

            let group_id = format!("{scope}:{best_id}");
            for e in members {
                let mid = e.get("model_id").and_then(Value::as_str).unwrap_or("");
                out.insert(
                    format!("{scope}::{mid}"),
                    json!({
                        "fold_group": group_id,
                        "fold_canonical": best_id,
                    }),
                );
                if mid != best_id {
                    alias_mirror.insert(mid.to_owned());
                }
            }
        }

        let mut by_family: IndexMap<String, Vec<&Map<String, Value>>> = IndexMap::new();
        for &(_, e) in entries {
            let mid = e.get("model_id").and_then(Value::as_str).unwrap_or("");
            if alias_mirror.contains(mid) {
                continue;
            }
            by_family.entry(family_key(mid)).or_default().push(e);
        }
        for (fam, members) in by_family {
            if fam.is_empty() || members.len() < 2 {
                continue;
            }
            let explicit: Vec<&Map<String, Value>> = members
                .iter()
                .copied()
                .filter(|m| {
                    m.get("recommended")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                })
                .collect();
            let pool = if explicit.is_empty() {
                &members
            } else {
                &explicit
            };
            let mut sorted_ids: Vec<&str> = pool
                .iter()
                .filter_map(|m| m.get("model_id").and_then(Value::as_str))
                .collect();
            sorted_ids.sort_by_key(|s| s.to_lowercase());
            let mut primary = sorted_ids[0];
            let mut best_key: Option<(Vec<u64>, isize)> = None;
            for &mid in &sorted_ids {
                let k = (version_tuple(mid), -(mid.chars().count() as isize));
                if best_key.as_ref().map(|b| k > *b).unwrap_or(true) {
                    best_key = Some(k);
                    primary = mid;
                }
            }
            let fam_id = format!("{scope}:{fam}");
            for e in members {
                let mid = e.get("model_id").and_then(Value::as_str).unwrap_or("");
                let full_key = format!("{scope}::{mid}");
                let slot = out
                    .entry(full_key)
                    .or_insert_with(|| Value::Object(Map::new()));
                if let Some(sobj) = slot.as_object_mut() {
                    sobj.insert("family".to_owned(), Value::String(fam_id.clone()));
                    sobj.insert(
                        "family_primary".to_owned(),
                        Value::String(primary.to_owned()),
                    );
                }
            }
        }
    }

    Ok(Value::Object(out))
}

pub fn op_sanitize_learned_limits(payload: &Value) -> RpcResult<Value> {
    let raw = payload.get("raw_limits").unwrap_or(&Value::Null);
    let max_entries = payload
        .get("max_entries")
        .and_then(Value::as_u64)
        .unwrap_or(2048) as usize;
    let max_key_chars = payload
        .get("max_key_chars")
        .and_then(Value::as_u64)
        .unwrap_or(256) as usize;
    let Some(src) = raw.as_object() else {
        return Ok(json!({"cleaned": {}, "changed": true}));
    };
    let mut cleaned: IndexMap<String, i64> = IndexMap::new();
    for (model, val) in src {
        if model.is_empty() || model != model.trim() || model.chars().count() > max_key_chars {
            continue;
        }
        let parsed: Option<i64> = match val {
            Value::Bool(b) => Some(if *b { 1 } else { 0 }),
            Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
            Value::String(s) => s.trim().parse::<i64>().ok(),
            _ => None,
        };
        if let Some(limit) = parsed {
            if (1..=MAX_LEARNED_MODEL_LIMIT).contains(&limit) {
                cleaned.insert(model.clone(), limit);
            }
        }
    }
    if cleaned.len() > max_entries {
        let drop_n = cleaned.len() - max_entries;
        let tail: IndexMap<String, i64> = cleaned.into_iter().skip(drop_n).collect();
        cleaned = tail;
    }
    let mut out_map = Map::new();
    for (k, v) in &cleaned {
        out_map.insert(k.clone(), json!(v));
    }
    let changed = &out_map != src;
    Ok(json!({"cleaned": Value::Object(out_map), "changed": changed}))
}

pub fn op_route_output_limit_key(payload: &Value) -> RpcResult<Value> {
    let arr = json!([
        payload
            .get("provider_id")
            .and_then(Value::as_str)
            .unwrap_or(""),
        payload
            .get("offering_id")
            .and_then(Value::as_str)
            .unwrap_or(""),
        payload
            .get("deployment_id")
            .and_then(Value::as_str)
            .unwrap_or(""),
        payload
            .get("protocol")
            .and_then(Value::as_str)
            .unwrap_or(""),
        payload.get("model").and_then(Value::as_str).unwrap_or(""),
    ]);
    let encoded = serde_json::to_string(&arr).unwrap_or_default();
    let digest = hex::encode(Sha256::digest(encoded.as_bytes()));
    Ok(Value::String(format!("route:v1:{digest}")))
}

fn token_limit_regexes() -> &'static Vec<(bool, Regex)> {
    static RES: OnceLock<Vec<(bool, Regex)>> = OnceLock::new();
    RES.get_or_init(|| {
        [
            (false, r"(?i)(?P<field>max_tokens|max_output_tokens|maxOutputTokens).*?range\s+is\s+from\s+\d+\s*\(?\s*inclusive\s*\)?\s+to\s+(?P<limit>\d+)\s*\(?\s*exclusive\s*\)?"),
            (false, r"(?i)(?P<field>max_tokens|max_output_tokens|maxOutputTokens).*?(?:less\s+than|below)\s+(?P<limit>\d+)"),
            (true, r"(?i)(?P<field>max_tokens|max_output_tokens|maxOutputTokens).*?\[\s*\d+\s*,\s*(?P<limit>\d+)\s*\]"),
            (true, r"(?i)(?P<field>max_tokens|max_output_tokens|maxOutputTokens).*?(?:at\s+most|less\s+than\s+or\s+equal\s+to|no\s+more\s+than|cannot\s+exceed|must\s+not\s+exceed|up\s+to|maximum\s+of|maximum\s+is)\s+(?P<limit>\d+)"),
            (true, r"(?i)(?P<field>max_tokens|max_output_tokens|maxOutputTokens).*?between\s+\d+\s+and\s+(?P<limit>\d+)"),
        ]
        .into_iter()
        .map(|(inc, pat)| (inc, Regex::new(pat).expect("static regex")))
        .collect()
    })
}

pub fn op_parse_token_limit_evidence(payload: &Value) -> RpcResult<Value> {
    let error_text = payload
        .get("error_text")
        .and_then(Value::as_str)
        .unwrap_or("");
    for (inclusive, re) in token_limit_regexes() {
        let Some(caps) = re.captures(error_text) else {
            continue;
        };
        let Some(field) = caps.name("field").map(|m| m.as_str()) else {
            continue;
        };
        let Some(boundary) = caps
            .name("limit")
            .and_then(|m| m.as_str().parse::<i64>().ok())
        else {
            continue;
        };
        let maximum = if *inclusive { boundary } else { boundary - 1 };
        if (1..=MAX_LEARNED_MODEL_LIMIT).contains(&maximum) {
            return Ok(json!({
                "field": field,
                "boundary": boundary,
                "inclusive": *inclusive,
            }));
        }
    }
    Ok(Value::Null)
}
