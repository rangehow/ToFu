//! Static configuration tables, pricing tier evaluation, and model alias groups.
//!
//! Pure-Rust authority for `lib/llm_dispatch/config/{_slots,_aliases,_pricing}.py`.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

/// `(tag, input_max_per_1m, output_max_per_1m)` — strict `<` on both axes.
pub const PRICING_TIERS: [(&str, f64, f64); 1] = [("cheap", 3.0, 15.0)];

pub const MANAGED_TIER_TAGS: [&str; 1] = ["cheap"];

/// Mirrors `lib.model_info.capability_taxonomy.DISPATCHER_NON_CHAT_CAPS`.
pub const DISPATCHER_NON_CHAT_CAPS: [&str; 8] = [
    "embedding",
    "reranking",
    "image_gen",
    "video_gen",
    "audio_gen",
    "transcription",
    "tts",
    "audio_chat",
];

pub const DEFAULT_USD_CNY_RATE: f64 = 7.24;

pub const MODEL_ALIAS_GROUPS: &[&[&str]] = &[
    &[
        "aws.fable-5",
        "fable-5",
        "us.anthropic.fable-5-v1:0",
        "claude-fable-5",
    ],
    &[
        "aws.fable-5.1",
        "fable-5.1",
        "us.anthropic.fable-5-1-v1:0",
        "claude-fable-5-1",
    ],
    &["claude-opus-5", "yuju-claude-opus-5-evaDaily"],
    &[
        "claude-opus-4.8",
        "aws.claude-opus-4.8",
        "claude-opus-4-8",
        "us.anthropic.claude-opus-4-8-v1:0",
        "yuju-claude-opus-4.8-evaDaily",
    ],
    &[
        "claude-opus-4.7",
        "aws.claude-opus-4.7",
        "claude-opus-4-7",
        "us.anthropic.claude-opus-4-7-v1:0",
        "yuju-claude-opus-4.7-evaDaily",
    ],
    &[
        "claude-opus-4.6",
        "aws.claude-opus-4.6",
        "aws.claude-opus-4.6-b",
        "vertex.claude-opus-4.6",
        "claude-opus-4-20250514",
        "claude-opus-4-6-20250514",
        "claude-opus-4-6",
        "us.anthropic.claude-opus-4-6-v1:0",
    ],
    &[
        "claude-sonnet-4.6",
        "aws.claude-sonnet-4.6",
        "claude-sonnet-4-20250514",
        "claude-sonnet-4-6-20250514",
        "claude-sonnet-4-6",
        "us.anthropic.claude-sonnet-4-6-v1:0",
    ],
    &[
        "deepseek-v4-flash",
        "deepseek-v4-flash-huawei",
        "deepseek-v4-flash-tencent",
        "deepseek-v4-flash-baidu",
        "deepseek-v4-flash-azure",
    ],
    &[
        "deepseek-flash",
        "deepseek-v4.1-flash",
        "deepseek-v4.1-flash-1017",
        "deepseek-v4-flash-meituan",
    ],
    &[
        "deepseek-v4-pro",
        "deepseek-v4-pro-tencent",
        "deepseek-v4-pro-0813",
    ],
    &["glm-5.1", "glm-5.1-huawei"],
];

pub fn alias_group_for(model: &str) -> Option<&'static [&'static str]> {
    MODEL_ALIAS_GROUPS
        .iter()
        .copied()
        .find(|group| group.contains(&model))
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DefaultSlotSpec {
    pub caps: Vec<String>,
    pub rpm: f64,
    pub latency: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream_only: Option<bool>,
}

fn spec(caps: &[&str], rpm: f64, latency: f64, cost: Option<f64>, stream_only: bool) -> Value {
    let mut obj = Map::new();
    obj.insert(
        "caps".into(),
        Value::Array(
            caps.iter()
                .map(|s| Value::String((*s).to_owned()))
                .collect(),
        ),
    );
    obj.insert("rpm".into(), json!(rpm as i64));
    obj.insert("latency".into(), json!(latency as i64));
    if let Some(c) = cost {
        obj.insert("cost".into(), json!(c));
    }
    if stream_only {
        obj.insert("stream_only".into(), Value::Bool(true));
    }
    Value::Object(obj)
}

type DefaultSlotRow = (
    &'static str,
    &'static [&'static str],
    f64,
    f64,
    Option<f64>,
    bool,
);

/// Complete `DEFAULT_SLOT_CONFIGS` reference table (excluding dynamic `gpt56_slot_configs()`).
pub fn default_slot_configs_map() -> Map<String, Value> {
    let mut m = Map::new();
    let rows: &[DefaultSlotRow] = &[
        // Anthropic Fable 5 / 5.1
        (
            "fable-5",
            &["text", "vision", "thinking"],
            30.0,
            5000.0,
            Some(0.015),
            false,
        ),
        (
            "aws.fable-5",
            &["text", "vision", "thinking"],
            30.0,
            5000.0,
            Some(0.015),
            false,
        ),
        (
            "us.anthropic.fable-5-v1:0",
            &["text", "vision", "thinking"],
            30.0,
            5000.0,
            Some(0.015),
            false,
        ),
        (
            "claude-fable-5",
            &["text", "vision", "thinking"],
            30.0,
            5000.0,
            Some(0.030),
            false,
        ),
        (
            "fable-5.1",
            &["text", "vision", "thinking"],
            30.0,
            5000.0,
            Some(0.030),
            false,
        ),
        (
            "aws.fable-5.1",
            &["text", "vision", "thinking"],
            30.0,
            5000.0,
            Some(0.030),
            false,
        ),
        (
            "us.anthropic.fable-5-1-v1:0",
            &["text", "vision", "thinking"],
            30.0,
            5000.0,
            Some(0.030),
            false,
        ),
        (
            "claude-fable-5-1",
            &["text", "vision", "thinking"],
            30.0,
            5000.0,
            Some(0.030),
            false,
        ),
        // Claude
        (
            "claude-sonnet-5",
            &["text", "vision", "thinking"],
            50.0,
            2000.0,
            Some(0.015),
            false,
        ),
        (
            "claude-opus-4-8",
            &["text", "vision", "thinking"],
            30.0,
            5000.0,
            Some(0.015),
            false,
        ),
        (
            "claude-opus-4-7",
            &["text", "vision", "thinking"],
            30.0,
            5000.0,
            Some(0.015),
            false,
        ),
        (
            "claude-opus-4-6",
            &["text", "vision", "thinking"],
            30.0,
            5000.0,
            Some(0.015),
            false,
        ),
        (
            "claude-sonnet-4-6",
            &["text", "vision", "thinking"],
            50.0,
            2000.0,
            Some(0.015),
            false,
        ),
        (
            "claude-haiku-4-5",
            &["text", "vision", "cheap"],
            100.0,
            1500.0,
            Some(0.005),
            false,
        ),
        (
            "claude-haiku-4-5-20251001",
            &["text", "vision", "cheap"],
            100.0,
            1500.0,
            Some(0.005),
            false,
        ),
        (
            "claude-opus-4-5",
            &["text", "vision", "thinking"],
            30.0,
            5000.0,
            Some(0.025),
            false,
        ),
        (
            "claude-sonnet-4-5",
            &["text", "vision", "thinking"],
            50.0,
            2000.0,
            Some(0.015),
            false,
        ),
        (
            "claude-opus-4-20250514",
            &["text", "vision", "thinking"],
            30.0,
            5000.0,
            Some(0.045),
            false,
        ),
        (
            "claude-sonnet-4-20250514",
            &["text", "vision", "thinking"],
            50.0,
            2000.0,
            Some(0.009),
            false,
        ),
        (
            "claude-3-5-sonnet-20241022",
            &["text", "vision"],
            50.0,
            2000.0,
            Some(0.009),
            false,
        ),
        (
            "claude-3-opus-20240229",
            &["text", "vision"],
            30.0,
            5000.0,
            Some(0.045),
            false,
        ),
        (
            "claude-3-5-haiku-20241022",
            &["text", "cheap"],
            100.0,
            1500.0,
            Some(0.003),
            false,
        ),
        (
            "aws.claude-opus-4.8",
            &["text", "vision", "thinking"],
            30.0,
            5000.0,
            Some(0.015),
            false,
        ),
        (
            "aws.claude-opus-4.7",
            &["text", "vision", "thinking"],
            30.0,
            5000.0,
            Some(0.015),
            false,
        ),
        (
            "us.anthropic.claude-opus-4-8-v1:0",
            &["text", "vision", "thinking"],
            30.0,
            5000.0,
            Some(0.015),
            false,
        ),
        (
            "us.anthropic.claude-opus-4-7-v1:0",
            &["text", "vision", "thinking"],
            30.0,
            5000.0,
            Some(0.015),
            false,
        ),
        (
            "us.anthropic.claude-opus-4-6-v1:0",
            &["text", "vision", "thinking"],
            30.0,
            5000.0,
            Some(0.015),
            false,
        ),
        (
            "us.anthropic.claude-sonnet-4-6-v1:0",
            &["text", "vision", "thinking"],
            50.0,
            2000.0,
            Some(0.009),
            false,
        ),
        (
            "us.anthropic.claude-sonnet-4-5-v1:0",
            &["text", "vision", "thinking"],
            50.0,
            2000.0,
            Some(0.009),
            false,
        ),
        (
            "us.anthropic.claude-opus-4-5-v1:0",
            &["text", "vision", "thinking"],
            30.0,
            5000.0,
            Some(0.015),
            false,
        ),
        (
            "us.anthropic.claude-haiku-4-5-v1:0",
            &["text", "vision", "cheap"],
            100.0,
            1500.0,
            Some(0.003),
            false,
        ),
        (
            "us.anthropic.claude-sonnet-4-20250514-v1:0",
            &["text", "vision", "thinking"],
            50.0,
            2000.0,
            Some(0.009),
            false,
        ),
        (
            "openai.gpt-oss-120b-1:0",
            &["text", "thinking", "cheap"],
            60.0,
            2000.0,
            Some(0.001),
            false,
        ),
        (
            "openai.gpt-oss-20b-1:0",
            &["text", "cheap"],
            120.0,
            1500.0,
            Some(0.0005),
            false,
        ),
        (
            "aws.claude-opus-4.6",
            &["text", "vision", "thinking"],
            30.0,
            5000.0,
            Some(0.025),
            false,
        ),
        (
            "aws.claude-opus-4.6-b",
            &["text", "vision", "thinking"],
            30.0,
            5000.0,
            Some(0.025),
            false,
        ),
        (
            "vertex.claude-opus-4.6",
            &["text", "vision", "thinking"],
            30.0,
            5000.0,
            Some(0.025),
            false,
        ),
        (
            "aws.claude-sonnet-4.6",
            &["text", "vision", "thinking"],
            50.0,
            2000.0,
            Some(0.015),
            false,
        ),
        (
            "vertex.claude-sonnet-4.6",
            &["text", "vision", "thinking"],
            50.0,
            2000.0,
            Some(0.015),
            false,
        ),
        // OpenAI
        (
            "gpt-5.5",
            &["text", "vision", "thinking"],
            60.0,
            5000.0,
            Some(0.030),
            false,
        ),
        (
            "gpt-5.4",
            &["text", "vision", "thinking"],
            30.0,
            3000.0,
            Some(0.015),
            false,
        ),
        (
            "gpt-5.4-pro",
            &["text", "vision", "thinking"],
            10.0,
            10000.0,
            Some(0.180),
            false,
        ),
        (
            "gpt-5.4-mini",
            &["text", "vision", "thinking", "cheap"],
            60.0,
            2000.0,
            Some(0.005),
            false,
        ),
        (
            "gpt-5.4-nano",
            &["text", "vision", "cheap"],
            200.0,
            1000.0,
            Some(0.001),
            false,
        ),
        (
            "o3",
            &["text", "vision", "thinking", "cheap"],
            30.0,
            5000.0,
            Some(0.010),
            false,
        ),
        (
            "o4-mini",
            &["text", "vision", "thinking", "cheap"],
            30.0,
            3000.0,
            Some(0.005),
            false,
        ),
        (
            "o3-mini",
            &["text", "vision", "thinking", "cheap"],
            30.0,
            3000.0,
            Some(0.005),
            false,
        ),
        (
            "gpt-4o",
            &["text", "vision", "cheap"],
            60.0,
            2000.0,
            Some(0.005),
            false,
        ),
        (
            "gpt-4o-mini",
            &["text", "vision", "cheap"],
            200.0,
            1500.0,
            Some(0.001),
            false,
        ),
        (
            "gpt-4-turbo",
            &["text", "vision"],
            30.0,
            3000.0,
            Some(0.020),
            false,
        ),
        (
            "gpt-4.1",
            &["text", "vision", "cheap"],
            30.0,
            3000.0,
            Some(0.010),
            false,
        ),
        (
            "gpt-4.1-mini",
            &["text", "vision", "cheap"],
            60.0,
            2000.0,
            Some(0.001),
            false,
        ),
        (
            "gpt-4.1-nano",
            &["text", "cheap"],
            200.0,
            1000.0,
            Some(0.001),
            false,
        ),
        // DeepSeek
        (
            "deepseek-flash",
            &["text", "vision", "thinking", "cheap"],
            60.0,
            2000.0,
            Some(0.0002),
            false,
        ),
        (
            "deepseek-v4-pro",
            &["text", "thinking", "cheap"],
            30.0,
            3000.0,
            Some(0.001),
            false,
        ),
        (
            "deepseek-v4-flash",
            &["text", "vision", "thinking", "cheap"],
            60.0,
            2000.0,
            Some(0.0002),
            false,
        ),
        (
            "deepseek-v4.1-flash",
            &["text", "vision", "thinking", "cheap"],
            60.0,
            2000.0,
            Some(0.0002),
            false,
        ),
        (
            "deepseek-v4.1-flash-1017",
            &["text", "vision", "thinking", "cheap"],
            60.0,
            2000.0,
            Some(0.0002),
            false,
        ),
        (
            "deepseek-v4-flash-huawei",
            &["text", "thinking", "cheap"],
            60.0,
            2000.0,
            Some(0.0002),
            false,
        ),
        (
            "deepseek-v4-flash-tencent",
            &["text", "thinking", "cheap"],
            60.0,
            2000.0,
            Some(0.0002),
            false,
        ),
        (
            "deepseek-v4-flash-yourprovider",
            &["text", "thinking", "cheap"],
            60.0,
            2000.0,
            Some(0.0002),
            false,
        ),
        (
            "deepseek-v4-flash-azure",
            &["text", "thinking", "cheap"],
            60.0,
            2000.0,
            Some(0.0002),
            false,
        ),
        (
            "deepseek-v4-pro-tencent",
            &["text", "thinking", "cheap"],
            30.0,
            3000.0,
            Some(0.001),
            false,
        ),
        (
            "deepseek-v4-pro-0813",
            &["text", "thinking", "cheap"],
            30.0,
            3000.0,
            Some(0.001),
            false,
        ),
        (
            "deepseek-v4-flash-vision-exp",
            &["text", "vision", "thinking", "cheap"],
            30.0,
            2000.0,
            Some(0.0002),
            false,
        ),
        (
            "deepseek-v3.2",
            &["text", "cheap"],
            60.0,
            2000.0,
            Some(0.001),
            false,
        ),
        // Gemini & misc
        (
            "gemini-2.5-pro",
            &["text", "vision", "thinking", "cheap"],
            100.0,
            2000.0,
            Some(0.005),
            false,
        ),
        (
            "gemini-2.5-flash",
            &["text", "vision", "cheap"],
            200.0,
            1500.0,
            Some(0.001),
            false,
        ),
        (
            "gemini-2.0-flash-lite",
            &["text", "cheap"],
            200.0,
            1000.0,
            Some(0.001),
            false,
        ),
        (
            "gemini-3.1-flash-lite-preview",
            &["text", "vision", "cheap"],
            30.0,
            1500.0,
            Some(0.001),
            false,
        ),
        (
            "gemini-3.1-flash-lite",
            &["text", "vision", "cheap"],
            30.0,
            1500.0,
            Some(0.001),
            false,
        ),
        (
            "gemini-2.5-flash-lite",
            &["text", "vision", "cheap"],
            200.0,
            1000.0,
            Some(0.001),
            false,
        ),
        (
            "doubao-seed-1-6-vision-250815",
            &["text", "vision", "cheap"],
            60.0,
            2000.0,
            Some(0.001),
            false,
        ),
        (
            "grok-4.6",
            &["text", "vision", "thinking"],
            30.0,
            3000.0,
            Some(0.010),
            false,
        ),
        (
            "aws.grok-4.7",
            &["text", "vision", "thinking"],
            30.0,
            3000.0,
            Some(0.010),
            false,
        ),
        (
            "kimi-k2.7-code",
            &["text", "thinking", "cheap"],
            30.0,
            3000.0,
            Some(0.003),
            false,
        ),
        (
            "kimi-k2.7-code-highspeed",
            &["text", "thinking", "cheap"],
            30.0,
            1500.0,
            Some(0.005),
            false,
        ),
        (
            "o3-pro",
            &["text", "thinking"],
            10.0,
            8000.0,
            Some(0.060),
            false,
        ),
        (
            "qwen-mt-plus",
            &["text", "cheap"],
            60.0,
            2000.0,
            Some(0.001),
            false,
        ),
        (
            "gpt-5.3-codex",
            &["text", "vision", "thinking"],
            10.0,
            3000.0,
            Some(0.006),
            false,
        ),
        (
            "gemini-3.1-pro-preview",
            &["text", "vision", "thinking", "cheap"],
            5.0,
            3000.0,
            Some(0.006),
            false,
        ),
        (
            "gemini-3-flash-preview",
            &["text", "vision", "thinking", "cheap", "audio_chat"],
            60.0,
            1500.0,
            Some(0.001),
            false,
        ),
        (
            "LongCat-Flash-Omni-2603",
            &["text", "vision", "audio_chat"],
            60.0,
            2000.0,
            Some(0.0),
            false,
        ),
        (
            "gemini-3.5-flash",
            &["text", "vision", "thinking", "cheap"],
            30.0,
            2000.0,
            Some(0.005),
            false,
        ),
        (
            "gemini-3.6-flash",
            &["text", "vision", "thinking", "cheap"],
            20.0,
            2000.0,
            Some(0.005),
            false,
        ),
        (
            "gemini-3.7-flash",
            &["text", "vision", "thinking", "cheap"],
            20.0,
            2000.0,
            Some(0.005),
            false,
        ),
        (
            "gemini-3.8-flash",
            &["text", "vision", "thinking", "cheap"],
            20.0,
            2000.0,
            Some(0.005),
            false,
        ),
        (
            "gemini-4-argon",
            &["text", "vision", "thinking", "cheap"],
            5.0,
            4000.0,
            Some(0.006),
            false,
        ),
        (
            "gemini-3.5-flash-lite",
            &["text", "vision", "thinking", "cheap"],
            20.0,
            1500.0,
            Some(0.001),
            false,
        ),
        // Qwen
        (
            "qwen3.6-plus",
            &["text", "vision", "thinking", "cheap"],
            60.0,
            2000.0,
            Some(0.002),
            false,
        ),
        (
            "qwen3.5-plus",
            &["text", "vision", "thinking", "cheap"],
            60.0,
            2000.0,
            Some(0.001),
            false,
        ),
        (
            "qwen3.5-flash",
            &["text", "thinking", "cheap"],
            120.0,
            1500.0,
            Some(0.001),
            false,
        ),
        (
            "qwen3-max",
            &["text", "thinking", "cheap"],
            30.0,
            3000.0,
            Some(0.004),
            false,
        ),
        (
            "qwen3-vl-plus",
            &["text", "vision", "thinking", "cheap"],
            30.0,
            3000.0,
            Some(0.002),
            false,
        ),
        (
            "qwen3-vl-flash",
            &["text", "vision", "thinking", "cheap"],
            60.0,
            2000.0,
            Some(0.001),
            false,
        ),
        (
            "qwen3-coder-plus",
            &["text", "thinking", "cheap"],
            30.0,
            3000.0,
            Some(0.004),
            false,
        ),
        (
            "qwen3-coder-flash",
            &["text", "thinking", "cheap"],
            60.0,
            2000.0,
            Some(0.002),
            false,
        ),
        (
            "qwen-plus",
            &["text", "thinking", "cheap"],
            60.0,
            2000.0,
            Some(0.002),
            false,
        ),
        (
            "qwen-max",
            &["text", "cheap"],
            30.0,
            3000.0,
            Some(0.004),
            false,
        ),
        (
            "qwen-flash",
            &["text", "thinking", "cheap"],
            120.0,
            1500.0,
            Some(0.001),
            false,
        ),
        (
            "qwq-plus",
            &["text", "thinking", "cheap"],
            60.0,
            2000.0,
            Some(0.002),
            true,
        ),
        (
            "qvq-max",
            &["text", "vision", "thinking", "cheap"],
            30.0,
            3000.0,
            Some(0.006),
            false,
        ),
        (
            "qvq-plus",
            &["text", "vision", "thinking", "cheap"],
            60.0,
            2000.0,
            Some(0.002),
            false,
        ),
        (
            "qwen-vl-max",
            &["text", "vision", "cheap"],
            30.0,
            3000.0,
            Some(0.002),
            false,
        ),
        (
            "qwen-vl-plus",
            &["text", "vision", "cheap"],
            60.0,
            2000.0,
            Some(0.001),
            false,
        ),
        (
            "qwen-turbo",
            &["text", "cheap"],
            200.0,
            1000.0,
            Some(0.001),
            false,
        ),
        (
            "qwen-long",
            &["text", "cheap"],
            60.0,
            2000.0,
            Some(0.001),
            false,
        ),
        // MiniMax
        (
            "MiniMax-M3.1-Flash-Preview",
            &["text", "vision", "thinking", "cheap"],
            60.0,
            2000.0,
            Some(0.002),
            false,
        ),
        (
            "MiniMax-M3",
            &["text", "vision", "thinking", "cheap"],
            60.0,
            2000.0,
            Some(0.002),
            false,
        ),
        (
            "MiniMax-M2",
            &["text", "vision", "cheap"],
            60.0,
            2000.0,
            Some(0.001),
            false,
        ),
        (
            "MiniMax-M2.1",
            &["text", "thinking", "cheap"],
            60.0,
            2000.0,
            Some(0.001),
            false,
        ),
        (
            "MiniMax-M2.1-highspeed",
            &["text", "thinking", "cheap"],
            60.0,
            1500.0,
            Some(0.002),
            false,
        ),
        (
            "MiniMax-M2.5",
            &["text", "thinking", "cheap"],
            60.0,
            2000.0,
            Some(0.001),
            false,
        ),
        (
            "MiniMax-M2.5-highspeed",
            &["text", "thinking", "cheap"],
            60.0,
            2000.0,
            Some(0.001),
            false,
        ),
        (
            "MiniMax-M2.7",
            &["text", "thinking", "cheap"],
            60.0,
            2000.0,
            Some(0.001),
            false,
        ),
        (
            "MiniMax-M2.7-highspeed",
            &["text", "thinking", "cheap"],
            60.0,
            2000.0,
            Some(0.001),
            false,
        ),
        (
            "M2-her",
            &["text", "cheap"],
            60.0,
            2000.0,
            Some(0.001),
            false,
        ),
        // Doubao
        (
            "Doubao-Seed-2.0-pro",
            &["text", "vision", "thinking", "cheap"],
            60.0,
            2000.0,
            Some(0.002),
            false,
        ),
        (
            "Doubao-Seed-2.0-lite",
            &["text", "cheap"],
            120.0,
            1500.0,
            Some(0.001),
            false,
        ),
        (
            "Doubao-Seed-2.0-mini",
            &["text", "cheap"],
            200.0,
            1000.0,
            Some(0.001),
            false,
        ),
        // GLM
        ("glm-5.3", &["text", "thinking"], 60.0, 3000.0, None, false),
        (
            "glm-5.2",
            &["text", "thinking"],
            60.0,
            3000.0,
            Some(0.004),
            false,
        ),
        (
            "glm-5.1",
            &["text", "thinking"],
            60.0,
            3000.0,
            Some(0.004),
            false,
        ),
        (
            "glm-5.1-huawei",
            &["text", "thinking"],
            60.0,
            3000.0,
            Some(0.004),
            false,
        ),
        (
            "glm-5",
            &["text", "thinking"],
            60.0,
            3000.0,
            Some(0.004),
            false,
        ),
        (
            "glm-4.7",
            &["text", "thinking", "cheap"],
            60.0,
            2000.0,
            Some(0.002),
            false,
        ),
        (
            "glm-4.5-air",
            &["text", "cheap"],
            120.0,
            1500.0,
            Some(0.001),
            false,
        ),
        (
            "glm-4.5-flash",
            &["text", "cheap"],
            200.0,
            1000.0,
            Some(0.0),
            false,
        ),
        (
            "glm-5v-turbo",
            &["text", "vision", "cheap"],
            60.0,
            2000.0,
            Some(0.002),
            false,
        ),
        // Mistral
        (
            "mistral-large-latest",
            &["text", "vision", "thinking", "cheap"],
            30.0,
            3000.0,
            Some(0.008),
            false,
        ),
        (
            "mistral-small-latest",
            &["text", "cheap"],
            60.0,
            2000.0,
            Some(0.001),
            false,
        ),
        (
            "mistral-medium-latest",
            &["text", "vision"],
            60.0,
            2000.0,
            Some(0.003),
            false,
        ),
        // xAI
        (
            "grok-3",
            &["text", "thinking"],
            30.0,
            3000.0,
            Some(0.010),
            false,
        ),
        (
            "grok-3-mini",
            &["text", "thinking", "cheap"],
            60.0,
            2000.0,
            Some(0.003),
            false,
        ),
        // Hunyuan
        (
            "hy4-preview",
            &["text", "thinking", "cheap"],
            30.0,
            3000.0,
            Some(0.003),
            false,
        ),
        (
            "hy3-preview",
            &["text", "thinking", "cheap"],
            30.0,
            3000.0,
            Some(0.002),
            false,
        ),
        (
            "hunyuan-2.0-thinking-20251109",
            &["text", "thinking", "cheap"],
            30.0,
            3000.0,
            Some(0.003),
            false,
        ),
        (
            "hunyuan-2.0-instruct-20251111",
            &["text", "cheap"],
            30.0,
            2500.0,
            Some(0.002),
            false,
        ),
        (
            "hunyuan-role-latest",
            &["text", "cheap"],
            30.0,
            2500.0,
            Some(0.002),
            false,
        ),
        // DeepSeek TokenHub
        (
            "deepseek-v3.1-terminus",
            &["text", "cheap"],
            60.0,
            2000.0,
            Some(0.001),
            false,
        ),
        (
            "deepseek-r1-0528",
            &["text", "thinking", "cheap"],
            30.0,
            3000.0,
            Some(0.002),
            false,
        ),
        (
            "deepseek-v3-0324",
            &["text", "cheap"],
            60.0,
            2000.0,
            Some(0.001),
            false,
        ),
        // GLM Turbo / Kimi / MiniMax TokenHub
        (
            "glm-5-turbo",
            &["text", "cheap"],
            60.0,
            2000.0,
            Some(0.002),
            false,
        ),
        (
            "kimi-k3",
            &["text", "vision", "video", "thinking", "cheap"],
            60.0,
            3000.0,
            Some(0.0083),
            false,
        ),
        (
            "kimi-k3.1-pro",
            &["text", "vision", "video", "thinking", "cheap"],
            60.0,
            3000.0,
            Some(0.006),
            false,
        ),
        (
            "kimi-k2.6",
            &["text", "cheap"],
            30.0,
            3000.0,
            Some(0.003),
            false,
        ),
        (
            "kimi-k2.5",
            &["text", "cheap"],
            30.0,
            3000.0,
            Some(0.002),
            false,
        ),
        (
            "minimax-m2.5",
            &["text", "cheap"],
            60.0,
            2000.0,
            Some(0.001),
            false,
        ),
        (
            "minimax-m2.7",
            &["text", "cheap"],
            60.0,
            2000.0,
            Some(0.001),
            false,
        ),
        // LongCat
        (
            "LongCat-Flash-Thinking-2601",
            &["text", "thinking", "cheap"],
            60.0,
            2000.0,
            Some(0.0),
            false,
        ),
        (
            "LongCat-Flash-Chat-2603",
            &["text", "cheap"],
            60.0,
            1500.0,
            Some(0.001),
            false,
        ),
        // Codex
        (
            "gpt-5.2-codex",
            &["text", "vision", "thinking"],
            10.0,
            5000.0,
            Some(0.0),
            false,
        ),
        (
            "gpt-5.1-codex-mini",
            &["text", "vision", "thinking"],
            20.0,
            3000.0,
            Some(0.0),
            false,
        ),
        (
            "codex-mini",
            &["text", "vision", "cheap"],
            20.0,
            2000.0,
            Some(0.0),
            false,
        ),
        // Image generation
        (
            "gpt-image-2.5-sunburst",
            &["image_gen"],
            5.0,
            30000.0,
            Some(0.065),
            false,
        ),
        (
            "gpt-image-1.5",
            &["image_gen"],
            10.0,
            30000.0,
            Some(0.043),
            false,
        ),
        (
            "gpt-image-2",
            &["image_gen"],
            10.0,
            30000.0,
            Some(0.065),
            false,
        ),
        (
            "gpt-image-1",
            &["image_gen"],
            10.0,
            30000.0,
            Some(0.040),
            false,
        ),
        (
            "gpt-image-1-mini",
            &["image_gen"],
            15.0,
            20000.0,
            Some(0.015),
            false,
        ),
        ("dall-e-3", &["image_gen"], 5.0, 30000.0, Some(0.040), false),
        (
            "gemini-3.1-flash-image-preview",
            &["image_gen"],
            10.0,
            30000.0,
            Some(0.015),
            false,
        ),
        (
            "gemini-3-pro-image-preview",
            &["image_gen"],
            10.0,
            30000.0,
            Some(0.020),
            false,
        ),
        (
            "gemini-2.5-flash-image",
            &["image_gen"],
            10.0,
            30000.0,
            Some(0.015),
            false,
        ),
        (
            "gemini-2.0-flash-preview-image-generation",
            &["image_gen"],
            10.0,
            30000.0,
            Some(0.010),
            false,
        ),
        // Speech-to-text
        (
            "gpt-4o-transcribe",
            &["transcription"],
            60.0,
            4000.0,
            Some(0.006),
            false,
        ),
        (
            "gpt-4o-mini-transcribe",
            &["transcription"],
            60.0,
            3000.0,
            Some(0.003),
            false,
        ),
        (
            "whisper-1",
            &["transcription"],
            60.0,
            4000.0,
            Some(0.006),
            false,
        ),
        (
            "whisper-large-v3-turbo",
            &["transcription"],
            120.0,
            2000.0,
            Some(0.0004),
            false,
        ),
        (
            "whisper-large-v3",
            &["transcription"],
            120.0,
            3000.0,
            Some(0.0004),
            false,
        ),
        (
            "Doubao-Seed-ASR-2.0",
            &["transcription"],
            60.0,
            3000.0,
            Some(0.001),
            false,
        ),
        // TTS
        ("tts-1", &["tts"], 60.0, 3000.0, Some(0.015), false),
        ("tts-1-hd", &["tts"], 60.0, 5000.0, Some(0.030), false),
        (
            "gpt-4o-mini-tts",
            &["tts"],
            60.0,
            3000.0,
            Some(0.012),
            false,
        ),
        // Embeddings
        (
            "text-embedding-v4",
            &["embedding"],
            100.0,
            500.0,
            Some(0.001),
            false,
        ),
        (
            "text-embedding-3-small",
            &["embedding"],
            60.0,
            500.0,
            Some(0.001),
            false,
        ),
        (
            "text-embedding-3-large",
            &["embedding"],
            60.0,
            500.0,
            Some(0.001),
            false,
        ),
    ];
    for &(name, caps, rpm, latency, cost, stream_only) in rows {
        m.insert(name.to_owned(), spec(caps, rpm, latency, cost, stream_only));
    }
    m
}

/// Evaluate whether `(inp, out, fallback_cost_per_1k)` falls inside a tier `(tag, in_max, out_max)`.
pub fn tier_matches(
    in_max: f64,
    out_max: f64,
    inp: Option<f64>,
    out: Option<f64>,
    fallback_cost_per_1k: Option<f64>,
) -> bool {
    if let (Some(i), Some(o)) = (inp, out) {
        return i < in_max && o < out_max;
    }
    if let Some(cost) = fallback_cost_per_1k {
        if cost > 0.0 {
            let blended_1m = cost * 1000.0;
            return blended_1m <= (in_max + out_max) / 2.0;
        }
    }
    false
}

/// Compute matching tier tags given resolved prices and optional blended cost fallback.
pub fn compute_pricing_tiers(
    inp: Option<f64>,
    out: Option<f64>,
    fallback_cost_per_1k: Option<f64>,
    tiers: &[(&str, f64, f64)],
) -> Vec<String> {
    let mut tags = Vec::new();
    for &(tag, in_max, out_max) in tiers {
        if tier_matches(in_max, out_max, inp, out, fallback_cost_per_1k) {
            tags.push(tag.to_owned());
        }
    }
    tags.sort();
    tags
}

/// Resolve a model row's USD price from top-level key or nested `pricing` (converting CNY -> USD).
pub fn row_price_usd(
    row: &Value,
    top_key: &str,
    nested_key: &str,
    usd_cny_rate: f64,
) -> Option<f64> {
    if let Some(v) = row.get(top_key).and_then(Value::as_f64) {
        return Some(v);
    }
    let pinfo = row.get("pricing")?.as_object()?;
    let val = pinfo.get(nested_key)?.as_f64()?;
    let currency = pinfo
        .get("currency")
        .and_then(Value::as_str)
        .unwrap_or("USD");
    if currency.eq_ignore_ascii_case("CNY") && usd_cny_rate > 0.0 {
        Some(val / usd_cny_rate)
    } else {
        Some(val)
    }
}

/// Re-evaluate managed pricing tier tags across a slice of model dicts.
/// `catalog_prices` provides pre-resolved `{model_id: (input, output)}` from `lib.pricing`.
pub fn reevaluate_pricing_tags(
    models: &mut [Value],
    catalog_prices: &BTreeMap<String, (Option<f64>, Option<f64>)>,
    strip_unpriced: bool,
    usd_cny_rate: f64,
    non_chat_caps: &BTreeSet<String>,
) -> Value {
    let managed: BTreeSet<String> = MANAGED_TIER_TAGS.iter().map(|s| (*s).to_owned()).collect();
    let mut added: BTreeMap<String, i64> = managed.iter().map(|t| (t.clone(), 0)).collect();
    let mut removed: BTreeMap<String, i64> = managed.iter().map(|t| (t.clone(), 0)).collect();
    let mut changed: i64 = 0;

    for row in models.iter_mut() {
        let mid = row
            .get("model_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if mid.is_empty() {
            continue;
        }
        let mut caps: BTreeSet<String> = match row.get("capabilities") {
            Some(Value::Array(arr)) => arr
                .iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect(),
            Some(Value::Null) | None => BTreeSet::new(),
            _ => {
                let mut s = BTreeSet::new();
                s.insert("text".to_owned());
                s
            }
        };

        // Non-chat models never carry pricing tier tags.
        if caps.iter().any(|c| non_chat_caps.contains(c)) {
            let stale: Vec<String> = caps
                .iter()
                .filter(|c| managed.contains(*c))
                .cloned()
                .collect();
            if !stale.is_empty() {
                for tag in stale {
                    caps.remove(&tag);
                    *removed.entry(tag).or_insert(0) += 1;
                }
                if let Some(obj) = row.as_object_mut() {
                    obj.insert(
                        "capabilities".into(),
                        Value::Array(caps.into_iter().map(Value::String).collect()),
                    );
                }
                changed += 1;
            }
            continue;
        }

        let row_inp = row_price_usd(row, "input_price", "input", usd_cny_rate);
        let row_out = row_price_usd(row, "output_price", "output", usd_cny_rate);
        let (cat_inp, cat_out) = catalog_prices.get(&mid).copied().unwrap_or((None, None));
        let eff_inp = row_inp.or(cat_inp);
        let eff_out = row_out.or(cat_out);
        let fallback_cost = row.get("cost").and_then(Value::as_f64);
        let has_cost = fallback_cost.is_some_and(|c| c != 0.0);

        if !strip_unpriced {
            let has_evidence = (eff_inp.is_some() && eff_out.is_some()) || has_cost;
            if !has_evidence {
                continue;
            }
        }

        let desired: BTreeSet<String> =
            compute_pricing_tiers(eff_inp, eff_out, fallback_cost, &PRICING_TIERS)
                .into_iter()
                .collect();
        let current_tier: BTreeSet<String> = caps
            .iter()
            .filter(|c| managed.contains(*c))
            .cloned()
            .collect();
        if current_tier == desired {
            continue;
        }
        for tag in managed.difference(&desired) {
            if caps.remove(tag) {
                *removed.entry(tag.clone()).or_insert(0) += 1;
            }
        }
        for tag in desired.difference(&current_tier) {
            caps.insert(tag.clone());
            *added.entry(tag.clone()).or_insert(0) += 1;
        }
        if let Some(obj) = row.as_object_mut() {
            obj.insert(
                "capabilities".into(),
                Value::Array(caps.into_iter().map(Value::String).collect()),
            );
        }
        changed += 1;
    }

    let log_summary = format_pricing_log_summary(&added, &removed, changed, models.len(), "");
    json!({
        "added": added,
        "removed": removed,
        "changed": changed,
        "total": models.len(),
        "log_summary": log_summary,
    })
}

pub fn format_pricing_log_summary(
    added: &BTreeMap<String, i64>,
    removed: &BTreeMap<String, i64>,
    changed: i64,
    total: usize,
    log_prefix: &str,
) -> Option<String> {
    if changed <= 0 {
        return None;
    }
    let mut tags: Vec<&str> = MANAGED_TIER_TAGS.to_vec();
    tags.sort_unstable();
    let mut parts = Vec::new();
    for tag in tags {
        let a = added.get(tag).copied().unwrap_or(0);
        let r = removed.get(tag).copied().unwrap_or(0);
        if a != 0 || r != 0 {
            parts.push(format!("{tag} +{a}/-{r}"));
        }
    }
    let prefix = if log_prefix.is_empty() {
        String::new()
    } else {
        format!("{log_prefix} ")
    };
    let detail = if parts.is_empty() {
        "no net change".to_owned()
    } else {
        parts.join(", ")
    };
    Some(format!(
        "[PricingTags] {prefix}re-evaluated {changed}/{total} models: {detail}"
    ))
}

pub fn default_non_chat_caps() -> BTreeSet<String> {
    DISPATCHER_NON_CHAT_CAPS
        .iter()
        .map(|s| (*s).to_owned())
        .collect()
}

pub fn is_chat_compatible(caps: &[String]) -> bool {
    let managed: BTreeSet<&str> = MANAGED_TIER_TAGS.iter().copied().collect();
    let non_chat: BTreeSet<&str> = DISPATCHER_NON_CHAT_CAPS.iter().copied().collect();
    let operational: Vec<&str> = caps
        .iter()
        .map(String::as_str)
        .filter(|c| !managed.contains(*c))
        .collect();
    !operational.is_empty() && !operational.iter().all(|c| non_chat.contains(*c))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_slot_configs_has_expected_entries() {
        let map = default_slot_configs_map();
        assert!(map.contains_key("claude-sonnet-4-6"));
        assert!(map.contains_key("glm-5.3"));
        assert!(map.contains_key("qwq-plus"));
        assert_eq!(map["qwq-plus"]["stream_only"], Value::Bool(true));
        assert!(!map.contains_key("deepseek-chat"));
    }

    #[test]
    fn pricing_tiers_and_reevaluate_strip_non_chat_and_convert_cny() {
        let mut models = vec![
            json!({"model_id": "text-embedding-3-small", "capabilities": ["embedding", "cheap"]}),
            json!({"model_id": "cny-cheap", "capabilities": ["text"], "pricing": {"input": 7.24, "output": 14.48, "currency": "CNY"}}),
            json!({"model_id": "expensive", "capabilities": ["text", "cheap"], "input_price": 5.0, "output_price": 25.0}),
        ];
        let summary = reevaluate_pricing_tags(
            &mut models,
            &BTreeMap::new(),
            true,
            DEFAULT_USD_CNY_RATE,
            &default_non_chat_caps(),
        );
        assert_eq!(summary["changed"], json!(3));
        assert_eq!(models[0]["capabilities"], json!(["embedding"]));
        assert_eq!(models[1]["capabilities"], json!(["cheap", "text"]));
        assert_eq!(models[2]["capabilities"], json!(["text"]));
    }
}
