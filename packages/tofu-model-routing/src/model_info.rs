//! Static model context-window profiles and release-date knowledge rules.

use std::collections::HashSet;
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Value};

#[derive(Default)]
pub struct ModelInfoState {
    pub gpt56_model_ids: HashSet<String>,
    pub gpt56_context_window: i64,
    pub gpt56_max_output_tokens: i64,
    pub gpt56_default_effort: String,
    pub gpt56_efforts: Vec<String>,
    pub gpt56_loaded: bool,
}

const EXACT_CONTEXT_RULES: &[(&str, i64, &str)] = &[
    ("gpt-6.3-astra", 1_050_000, "vendor_official"),
    ("deepseek-v4.1-flash-1214", 1_048_576, "vendor_official"),
    ("kimi-k3.1", 1_048_576, "vendor_official"),
    ("kimi-k3", 1_000_000, "repository_verified"),
    ("gpt-5.5", 1_050_000, "vendor_official"),
    ("gpt-5.4-mini", 400_000, "vendor_official"),
    ("gpt-5.4", 1_000_000, "vendor_official"),
    ("gpt-5.3-codex-spark", 128_000, "vendor_official"),
    ("gemini-helium", 1_048_576, "vendor_official"),
    ("gemini-4-neon", 1_048_576, "vendor_official"),
    ("gemini-4-argon", 1_048_576, "vendor_official"),
    ("gemini-4-carbon", 1_048_576, "vendor_official"),
    ("gemini-4-hydrogen", 1_048_576, "vendor_official"),
    ("gemma-4-31b-it", 262_144, "vendor_official"),
    ("gemini-omni-1.2-flash", 131_072, "vendor_official"),
    ("gemini-omni-1.1-flash", 131_072, "vendor_official"),
    ("gemini-3.5-flash-lite", 1_000_000, "vendor_official"),
    ("gemini-3.5-flash", 1_000_000, "vendor_official"),
    ("gemini-3.6-flash", 1_000_000, "vendor_official"),
    ("gemini-3.7-flash", 1_000_000, "vendor_official"),
    ("gemini-3.8-flash", 1_000_000, "vendor_official"),
    ("glm-5.4", 1_000_000, "vendor_official"),
    ("glm-5.1", 200_000, "vendor_official"),
    ("glm-5.2", 1_000_000, "vendor_official"),
    ("claude-opus-5.5", 1_000_000, "vendor_official"),
    ("claude-opus-5-5", 1_000_000, "vendor_official"),
    ("mistral-large-4-0", 1_000_000, "vendor_official"),
    ("step-5-preview", 1_000_000, "vendor_official"),
    ("step-5", 1_000_000, "vendor_official"),
    ("grok-4.7", 500_000, "vendor_official"),
    ("grok-4.6", 500_000, "vendor_official"),
    ("glm-5.3", 1_000_000, "vendor_official"),
    ("glm-5v-turbo", 200_000, "vendor_official"),
    ("hy3-preview", 256_000, "vendor_official"),
    ("hy4-flash", 1_048_576, "vendor_official"),
    ("hy4-preview", 1_000_000, "vendor_official"),
    ("hy4", 1_000_000, "vendor_official"),
    ("longcat-2.0", 1_000_000, "vendor_official"),
    ("longcat-2.5", 1_048_576, "vendor_official"),
    ("qwen3.8-omni-flash", 1_000_000, "vendor_official"),
    ("qwen3.8-27b", 1_000_000, "vendor_official"),
    ("mimo-v2.6", 1_000_000, "vendor_official"),
    ("minimax-m4", 1_000_000, "vendor_official"),
    ("muse-spark-1.3", 1_048_576, "vendor_official"),
    ("muse-ember-1.1", 1_048_576, "vendor_official"),
    ("muse-ember-1.0", 1_048_576, "vendor_official"),
    ("nemotron-3.5-super-vl", 1_048_576, "vendor_official"),
    ("nemotron-3.5-lightning", 1_000_000, "vendor_official"),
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
    ("gpt-6-3-astra", "2026-12-11"),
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
    ("o3-2025-04-16", "2025-04-16"),
    ("o3", "2025-04-16"),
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
    ("gemini-helium", "2026-12-18"),
    ("gemini-4-neon", "2026-11-18"),
    ("gemini-4-argon", "2026-10"),
    ("gemini-4-carbon", "2026-11-10"),
    ("gemini-4-hydrogen", "2026-11-12"),
    ("gemma-4-31b-it", "2026-04-02"),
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
    ("deepseek-v4-1-flash-1214", "2026-12-14"),
    ("deepseek-v4-1-flash-1017", "2026-10-17"),
    ("deepseek-v4-1-flash", "2026-09-10"),
    ("deepseek-flash", "2026-09-10"),
    ("deepseek-v4-pro-0813", "2026-08-12"),
    ("deepseek-v4-pro", "2026-05"),
    ("deepseek-v4-flash", "2026-05"),
    ("deepseek-v3-2", "2025-09"),
    // Zhipu GLM
    ("glm-5-4", "2026-11-23"),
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
    ("minimax-h3-highspeed", "2026-07-31"),
    ("minimax-h3-lite", "2026-07-31"),
    ("minimax-h3", "2026-07-31"),
    ("minimax-hailuo-2-3-fast", "2025-10-28"),
    ("minimax-hailuo-2-3", "2025-10-28"),
    ("minimax-hailuo-02", "2025-06-18"),
    // Alibaba Wan (Bailian release listings; snapshots share the base rows)
    ("wan3-0-video-prime", "2026-08-20"),
    ("wan3-0-video", "2026-08-06"),
    ("wan2-7-videoedit", "2026-04-03"),
    ("wan2-7-t2v", "2026-04-03"),
    ("wan2-7-i2v", "2026-04-03"),
    ("wan2-7-r2v", "2026-04-03"),
    ("wan2-6-r2v-flash", "2026-01-29"),
    ("wan2-6-i2v-flash", "2026-01-15"),
    ("wan2-6-r2v", "2025-12-16"),
    ("wan2-6-t2v", "2025-12-03"),
    ("wan2-6-i2v", "2025-12-03"),
    ("wan2-5-t2v-preview", "2025-09-19"),
    ("wan2-5-i2v-preview", "2025-09-19"),
    ("wan2-2-animate-move", "2025-09-19"),
    ("wan2-2-animate-mix", "2025-09-19"),
    ("wan2-2-kf2v-flash", "2025-09-12"),
    ("wan2-2-i2v-flash", "2025-08-11"),
    ("wan2-2-t2v-plus", "2025-07-28"),
    ("wan2-2-i2v-plus", "2025-07-28"),
    ("wanx2-1-vace-plus", "2025-05-14"),
    ("wanx2-1-kf2v-plus", "2025-04-21"),
    ("wanx2-1-i2v-turbo", "2025-02-27"),
    ("wanx2-1-i2v-plus", "2025-01-20"),
    ("wanx2-1-t2v-turbo", "2025-01-09"),
    ("wanx2-1-t2v-plus", "2025-01-09"),
    // Kuaishou Kling (2.5 Turbo month per models.dev; O1 undated officially)
    ("kling-4-0-flash", "2026-11-04"),
    ("kling-4-0", "2026-10-28"),
    ("kling-3-0-turbo", "2026-06-17"),
    ("kling-3-0-omni", "2026-02-25"),
    ("kling-3-0", "2026-02-25"),
    ("kling-2-6", "2025-12-15"),
    ("kling-2-5-turbo", "2025-09-23"),
    // Runway / PixVerse (official models tables and changelogs)
    ("gen4-5", "2026-02-10"),
    ("gen4_turbo", "2025-04-04"),
    ("aleph2", "2026-06-02"),
    ("act_two", "2025-07-21"),
    ("v6-max", "2026-10-22"),
    ("c1", "2026-04-07"),
    ("v6", "2026-03-31"),
    ("v5-6", "2026-01-26"),
    ("v5", "2025-08-29"),
    // ByteDance Seedance (Ark announcement groups; mini month per models.dev)
    ("doubao-seedance-2-5-flash-261115", "2026-11"),
    ("doubao-seedance-2-5-260628", "2026-06"),
    ("doubao-seedance-2-0-mini-260615", "2026-06"),
    ("doubao-seedance-2-0-fast-260128", "2026-04"),
    ("doubao-seedance-2-0-260128", "2026-04"),
    // xAI Grok Imagine Video
    ("grok-imagine-video-1-5-lite", "2026-10-01"),
    ("grok-imagine-video-1-5", "2026-06-16"),
    ("grok-imagine-video", "2026-01-28"),
    ("minimax-m4", "2026-12-03"),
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
    ("hy4-flash", "2026-11-16"),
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
    ("muse-ember-1-1", "2026-12-08"),
    ("muse-ember-1-0", "2026-11-09"),
    // NVIDIA
    ("nemotron-3-5-super-vl", "2026-10-15"),
    ("nemotron-3-5-lightning", "2026-08-11"),
    // StepFun / Mistral / Thinking Machines / xAI
    ("step-5-preview", "2026-09-20"),
    ("step-5", "2026-11-30"),
    ("mistral-large-4-0", "2026-10-06"),
    ("inkling-2-small", "2026-11-05"),
    ("grok-4-7", "2026-09-21"),
    ("grok-4-6", "2026-08"),
    ("grok-4-20-multi-agent", "2026-03"),
    ("grok-4-20", "2026-06"),
    ("grok-4-1-mini", "2026-04"),
];

fn is_claude(model: &str) -> bool {
    let m = model.to_lowercase();
    m.contains("claude") || m.contains("anthropic") || m.contains("fable")
}

fn claude_line_version(model: &str, line: &str) -> Option<(i64, i64)> {
    if !is_claude(model) {
        return None;
    }
    let m = model.to_lowercase();
    let needle = line.to_lowercase();
    if needle.is_empty() {
        return None;
    }
    let bytes = m.as_bytes();
    let mut start = 0;
    while let Some(pos) = m[start..].find(&needle) {
        let mut idx = start + pos + needle.len();
        if idx < bytes.len() && matches!(bytes[idx], b'-' | b'_' | b'.') {
            idx += 1;
        }
        let d1_start = idx;
        while idx < bytes.len() && bytes[idx].is_ascii_digit() {
            idx += 1;
        }
        let d1_len = idx - d1_start;
        if (1..=2).contains(&d1_len) {
            let major: i64 = m[d1_start..idx].parse().ok()?;
            let mut minor: i64 = 0;
            if idx < bytes.len() && matches!(bytes[idx], b'-' | b'_' | b'.') {
                let d2_start = idx + 1;
                let mut j = d2_start;
                while j < bytes.len() && bytes[j].is_ascii_digit() {
                    j += 1;
                }
                let d2_len = j - d2_start;
                if (1..=2).contains(&d2_len) {
                    minor = m[d2_start..j].parse().unwrap_or(0);
                }
            }
            return Some((major, minor));
        }
        start = start + pos + 1;
    }
    None
}

fn is_deepseek(model: &str) -> bool {
    model.to_lowercase().contains("deepseek")
}

/// Matches `deepseek[-_.]?v(\d)(?:[-_.]?(\d))?(?!\d)` without lookahead regex engine.
fn deepseek_line_version(model: &str) -> Option<(i64, i64)> {
    if !is_deepseek(model) {
        return None;
    }
    let m = model.to_lowercase();
    let bytes = m.as_bytes();
    let mut start = 0;
    while let Some(pos) = m[start..].find("deepseek") {
        let mut idx = start + pos + "deepseek".len();
        if idx < bytes.len() && matches!(bytes[idx], b'-' | b'_' | b'.') {
            idx += 1;
        }
        if idx + 1 < bytes.len() && bytes[idx] == b'v' && bytes[idx + 1].is_ascii_digit() {
            let major = i64::from(bytes[idx + 1] - b'0');
            let after_major = idx + 2;
            // Try matching the optional `(?:[-_.]?(\d))` group first (greedy).
            let mut minor_idx = after_major;
            if minor_idx < bytes.len() && matches!(bytes[minor_idx], b'-' | b'_' | b'.') {
                minor_idx += 1;
            }
            if minor_idx < bytes.len()
                && bytes[minor_idx].is_ascii_digit()
                && !bytes.get(minor_idx + 1).is_some_and(u8::is_ascii_digit)
            {
                let minor = i64::from(bytes[minor_idx] - b'0');
                return Some((major, minor));
            }
            // Otherwise fall back to skipping the optional minor group if next byte is not a digit.
            if !bytes.get(after_major).is_some_and(u8::is_ascii_digit) {
                return Some((major, 0));
            }
        }
        start = start + pos + 1;
    }
    None
}

fn is_official_gpt56_model(state: &ModelInfoState, model: &str) -> bool {
    let key = model.trim().to_lowercase();
    if state.gpt56_loaded {
        return state.gpt56_model_ids.contains(&key);
    }
    matches!(
        key.as_str(),
        "gpt-5.6-sol" | "gpt-5.6-terra" | "gpt-5.6-luna" | "gpt-5.6"
    )
}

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

fn matches_exact_rule_boundary(lower_raw: &str, needle_raw: &str) -> bool {
    if lower_raw.is_empty() || needle_raw.is_empty() {
        return false;
    }
    let fold = |s: &str| -> String {
        s.chars()
            .map(|c| match c {
                '.' | '_' => '-',
                other => other.to_ascii_lowercase(),
            })
            .collect()
    };
    let folded_raw = fold(lower_raw);
    let folded_needle = fold(needle_raw);
    let orig_bytes = lower_raw.as_bytes();
    let fb = folded_raw.as_bytes();
    let nb = folded_needle.as_bytes();
    if nb.is_empty() || nb.len() > fb.len() {
        return false;
    }
    let needle_ends_digit = nb.last().is_some_and(u8::is_ascii_digit);
    let is_delim = |b: u8| matches!(b, b'/' | b'-' | b'_' | b':' | b' ');

    let mut start = 0usize;
    while let Some(rel) = folded_raw[start..].find(&folded_needle) {
        let pos = start + rel;
        let end = pos + nb.len();
        let left_ok = pos == 0 || is_delim(fb[pos - 1]);
        let right_ok = end == fb.len() || is_delim(fb[end]);
        if left_ok && right_ok {
            if needle_ends_digit && end < fb.len() {
                // Reject minor-version continuations such as `kimi-k3` matching
                // `kimi-k3.2-flash`, `kimi-k3-2-flash`, or `claude-opus-5`
                // matching `claude-opus-5-6` / `claude-opus-5.6`.
                if orig_bytes.get(end) == Some(&b'.')
                    && orig_bytes.get(end + 1).is_some_and(u8::is_ascii_digit)
                {
                    start = pos + 1;
                    continue;
                }
                if matches!(orig_bytes.get(end), Some(b'-' | b'_')) {
                    let rest = &orig_bytes[end + 1..];
                    let tok_len = rest
                        .iter()
                        .position(|&b| is_delim(b) || b == b'.')
                        .unwrap_or(rest.len());
                    let next_tok = &rest[..tok_len];
                    if (1..=2).contains(&next_tok.len()) && next_tok.iter().all(u8::is_ascii_digit)
                    {
                        start = pos + 1;
                        continue;
                    }
                }
            }
            return true;
        }
        start = pos + 1;
    }
    false
}

fn exact_context_rules_lower() -> &'static Vec<(String, i64, &'static str)> {
    static RULES: OnceLock<Vec<(String, i64, &'static str)>> = OnceLock::new();
    RULES.get_or_init(|| {
        EXACT_CONTEXT_RULES
            .iter()
            .map(|&(n, w, s)| (n.to_ascii_lowercase(), w, s))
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

pub fn op_static_context_profile(state: &ModelInfoState, payload: &Value) -> Result<Value, String> {
    let raw = payload.get("model").and_then(Value::as_str).unwrap_or("");
    let name = raw.to_lowercase();
    if name.is_empty() {
        return Ok(json!({"window": Value::Null, "source": "unknown", "exact": false}));
    }
    if let Some(overlay) = crate::catalog_overlay::active_catalog_overlay() {
        let stripped = crate::creator_identity::strip_routing_decoration(raw).to_lowercase();
        for key in [name.as_str(), stripped.as_str()] {
            if let Some(&win) = overlay.context_windows.get(key) {
                if win > 0 {
                    return Ok(
                        json!({"window": win, "source": "cloud_catalog_overlay", "exact": true}),
                    );
                }
            }
        }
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
    for (needle, window, source) in exact_context_rules_lower() {
        if matches_exact_rule_boundary(&name, needle) {
            return Ok(json!({"window": *window, "source": *source, "exact": true}));
        }
    }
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

pub fn op_release_date(payload: &Value) -> Result<Value, String> {
    let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
    let trimmed = model.trim();
    if trimmed.is_empty() {
        return Ok(Value::Null);
    }
    if let Some(overlay) = crate::catalog_overlay::active_catalog_overlay() {
        let lower = trimmed.to_lowercase();
        let stripped = crate::creator_identity::strip_routing_decoration(trimmed).to_lowercase();
        for key in [trimmed, lower.as_str(), stripped.as_str()] {
            if let Some(Value::String(date)) = overlay.release_dates.get(key) {
                if !date.is_empty() {
                    return Ok(Value::String(date.clone()));
                }
            }
        }
    }
    let lower = trimmed.to_lowercase();
    let folded = lower.replace('.', "-");
    for &(needle, date) in RELEASE_RULES {
        if matches!(needle, "o3" | "c1" | "v5" | "v6" | "hy3" | "hy4") {
            // Short 2-3 char model slugs must match on token boundaries so
            // unrelated IDs like "foo3", "acme-rc1", "llama-v5", or "qwen-v6"
            // do not falsely inherit OpenAI o3 / PixVerse / Hunyuan dates.
            let matched = if needle == "o3" {
                folded == "o3"
                    || folded.starts_with("o3-")
                    || folded.ends_with("/o3")
                    || folded.contains("/o3-")
            } else if matches!(needle, "c1" | "v5" | "v6") {
                folded == needle
                    || folded.starts_with(&format!("{needle}-"))
                    || folded.ends_with(&format!("/{needle}"))
                    || folded.contains(&format!("/{needle}-"))
                    || (folded.contains("pixverse") && matches_exact_rule_boundary(&lower, needle))
            } else {
                matches_exact_rule_boundary(&lower, needle)
            };
            if matched {
                return Ok(Value::String(date.to_owned()));
            }
            continue;
        }
        if matches_exact_rule_boundary(&lower, needle) {
            return Ok(Value::String(date.to_owned()));
        }
    }
    Ok(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_release_dates_and_static_context_profiles() {
        assert_eq!(
            op_release_date(&json!({"model": "kimi-k3.1-pro"})).unwrap(),
            json!("2026-10-23")
        );
        let profile = op_static_context_profile(
            &ModelInfoState::default(),
            &json!({"model": "kimi-k3.1-pro"}),
        )
        .unwrap();
        assert_eq!(profile["window"], json!(1_048_576));
        assert_eq!(profile["exact"], json!(true));
        assert_eq!(deepseek_line_version("deepseek-v4.1-flash"), Some((4, 1)));
        assert_eq!(deepseek_line_version("deepseek-v4-flash"), Some((4, 0)));
        assert_eq!(deepseek_line_version("deepseek-v410"), None);
    }

    #[test]
    fn release_date_and_context_rules_reject_minor_version_prefix_collisions() {
        // `kimi-k3` (2026-07 / 1_000_000) must NEVER leak onto `kimi-k3.2-flash`.
        assert_eq!(
            op_release_date(&json!({"model": "kimi-k3.2-flash"})).unwrap(),
            Value::Null
        );
        assert_eq!(
            op_release_date(&json!({"model": "kimi-k3-2-flash"})).unwrap(),
            Value::Null
        );
        assert_eq!(
            op_release_date(&json!({"model": "claude-opus-5-6"})).unwrap(),
            Value::Null
        );
        assert_eq!(
            op_release_date(&json!({"model": "claude-opus-5.6"})).unwrap(),
            Value::Null
        );
        assert_eq!(
            op_release_date(&json!({"model": "minimax-m3.2"})).unwrap(),
            Value::Null
        );
        let k32_ctx = op_static_context_profile(
            &ModelInfoState::default(),
            &json!({"model": "kimi-k3.2-flash"}),
        )
        .unwrap();
        assert_eq!(k32_ctx["exact"], json!(false));

        // Exact rules and dated/context variants of the same version still match.
        assert_eq!(
            op_release_date(&json!({"model": "kimi-k3"})).unwrap(),
            json!("2026-07")
        );
        assert_eq!(
            op_release_date(&json!({"model": "kimi-k3-256k"})).unwrap(),
            json!("2026-07")
        );
        assert_eq!(
            op_release_date(&json!({"model": "kimi-k3.1-pro"})).unwrap(),
            json!("2026-10-23")
        );
        assert_eq!(
            op_release_date(&json!({"model": "gpt-5.4-2026-05-01"})).unwrap(),
            json!("2026-05")
        );
        assert_eq!(
            op_release_date(&json!({"model": "gemini-helium"})).unwrap(),
            json!("2026-12-18")
        );
        let k3_ctx = op_static_context_profile(
            &ModelInfoState::default(),
            &json!({"model": "kimi-k3-256k"}),
        )
        .unwrap();
        assert_eq!(k3_ctx["window"], json!(1_000_000));
        assert_eq!(k3_ctx["exact"], json!(true));
    }
}
