//! Authoritative static model pricing tables and dated-checkpoint folding.
//!
//! Single source of truth for:
//! - `DEFAULT_USD_CNY_RATE` and `DEFAULT_USD_DISPLAY_RATES`
//! - `MODEL_PRICING` (flat, tiered, and peak-scheduled model rate cards)
//! - `QWEN_PRICING_CNY` (legacy CNY tiered pricing table)
//! - GPT-5.6+ contract pricing rows loaded from `lib/model_info/data/openai.json`
//! - Dated-checkpoint pin folding (`-MMDD` / `-YYYYMMDD`)

#[cfg(test)]
use std::fs;

#[cfg(test)]
use serde_json::{json, Map, Value};

#[cfg(test)]
use crate::error::{CoreUtilsError, CoreUtilsResult};

#[cfg(test)]
pub const DEFAULT_USD_CNY_RATE: f64 = 7.24;

#[cfg(test)]
pub const DEFAULT_USD_DISPLAY_RATES: &[(&str, f64)] = &[
    ("USD", 1.0),
    ("CNY", DEFAULT_USD_CNY_RATE),
    ("JPY", 159.0),
    ("KRW", 1385.0),
];

#[cfg(test)]
#[derive(Clone, Copy)]
struct PeakSpec {
    mul: f64,
    windows: &'static [(i64, i64)],
    tz_offset: i64,
    weekdays: &'static [i64],
    effective_from: i64,
}

#[cfg(test)]
#[derive(Clone, Copy)]
struct TierSpec {
    id: &'static str,
    max_prompt_tokens: i64,
    input: f64,
    output: f64,
    cache_write_mul: f64,
    cache_read_mul: f64,
}

#[cfg(test)]
#[derive(Clone, Copy)]
struct ModelRowSpec {
    id: &'static str,
    input: f64,
    output: f64,
    cache_write_mul: f64,
    cache_read_mul: f64,
    name: &'static str,
    peak: Option<PeakSpec>,
    context_tiers: &'static [TierSpec],
}

#[cfg(test)]
#[derive(Clone, Copy)]
struct QwenRowSpec {
    id: &'static str,
    input: &'static [(i64, f64)],
    output: &'static [(i64, f64)],
    cache_write_mul: Option<f64>,
}

#[cfg(test)]
const DEEPSEEK_V41_PEAK: PeakSpec = PeakSpec {
    mul: 2.0,
    windows: &[(1, 4), (6, 10)],
    tz_offset: 0,
    weekdays: &[0, 1, 2, 3, 4],
    effective_from: 1_786_900_800,
};

#[cfg(test)]
const GPT55_TIERS: &[TierSpec] = &[
    TierSpec {
        id: "ctx_le_272000",
        max_prompt_tokens: 272_000,
        input: 5.0,
        output: 30.0,
        cache_write_mul: 1.25,
        cache_read_mul: 0.1,
    },
    TierSpec {
        id: "ctx_gt_272000",
        max_prompt_tokens: 1_050_000,
        input: 10.0,
        output: 45.0,
        cache_write_mul: 1.25,
        cache_read_mul: 0.1,
    },
];

#[cfg(test)]
const MUSE_EMBER_TIERS: &[TierSpec] = &[
    TierSpec {
        id: "ctx_le_200000",
        max_prompt_tokens: 200_000,
        input: 0.1,
        output: 0.5,
        cache_write_mul: 1.0,
        cache_read_mul: 0.04,
    },
    TierSpec {
        id: "ctx_gt_200000",
        max_prompt_tokens: 1_048_576,
        input: 0.3,
        output: 1.5,
        cache_write_mul: 1.0,
        cache_read_mul: 0.04,
    },
];

#[cfg(test)]
const fn flat_row(
    id: &'static str,
    input: f64,
    output: f64,
    cache_write_mul: f64,
    cache_read_mul: f64,
    name: &'static str,
) -> ModelRowSpec {
    ModelRowSpec {
        id,
        input,
        output,
        cache_write_mul,
        cache_read_mul,
        name,
        peak: None,
        context_tiers: &[],
    }
}

// Entries declared before `gpt56_pricing_rows()` in `MODEL_PRICING`.
// RETIRED 2026-07-24: `deepseek-chat` and `deepseek-reasoner` removed; do NOT re-add.
// Note: `claude-sonnet-5` promo ($2/$10) ended 2026-08-31; standard $3.0/$15.0 applies.
#[cfg(test)]
const MODEL_ROWS_BEFORE_GPT56: &[ModelRowSpec] = &[
    flat_row("fable-5", 5.0, 25.0, 1.25, 0.1, "Fable 5"),
    flat_row("aws.fable-5", 5.0, 25.0, 1.25, 0.1, "Fable 5"),
    flat_row(
        "us.anthropic.fable-5-v1:0",
        5.0,
        25.0,
        1.25,
        0.1,
        "Fable 5 (Bedrock)",
    ),
    flat_row("claude-fable-5", 9.94, 49.72, 1.25, 0.1, "Fable 5"),
    flat_row("fable-5.1", 10.0, 50.0, 1.25, 0.025, "Fable 5.1"),
    flat_row("aws.fable-5.1", 10.0, 50.0, 1.25, 0.025, "Fable 5.1"),
    flat_row(
        "us.anthropic.fable-5-1-v1:0",
        10.0,
        50.0,
        1.25,
        0.025,
        "Fable 5.1 (Bedrock)",
    ),
    flat_row("claude-fable-5-1", 10.0, 50.0, 1.25, 0.025, "Fable 5.1"),
    flat_row("claude-fable-5-2", 8.0, 40.0, 1.25, 0.025, "Fable 5.2"),
    flat_row("claude-opus-5.5", 4.0, 20.0, 1.25, 0.05, "Claude Opus 5.5"),
    flat_row("claude-opus-5-5", 4.0, 20.0, 1.25, 0.05, "Claude Opus 5.5"),
    flat_row("claude-opus-5", 5.0, 25.0, 1.25, 0.1, "Claude Opus 5"),
    flat_row("claude-sonnet-5", 3.0, 15.0, 1.25, 0.1, "Claude Sonnet 5"),
    flat_row(
        "claude-sonnet-5.5",
        2.0,
        10.0,
        1.25,
        0.05,
        "Claude Sonnet 5.5",
    ),
    flat_row(
        "claude-sonnet-5-5",
        2.0,
        10.0,
        1.25,
        0.05,
        "Claude Sonnet 5.5",
    ),
    flat_row("claude-opus-4.8", 5.0, 25.0, 1.25, 0.1, "Claude Opus 4.8"),
    flat_row("claude-opus-4.7", 5.0, 25.0, 1.25, 0.1, "Claude Opus 4.7"),
    flat_row("claude-opus-4.6", 5.0, 25.0, 1.25, 0.1, "Claude Opus 4.6"),
    flat_row(
        "claude-sonnet-4.6",
        3.0,
        15.0,
        1.25,
        0.1,
        "Claude Sonnet 4.6",
    ),
    flat_row("claude-opus-4.5", 5.0, 25.0, 1.25, 0.1, "Claude Opus 4.5"),
    flat_row(
        "claude-sonnet-4.5",
        3.0,
        15.0,
        1.25,
        0.1,
        "Claude Sonnet 4.5",
    ),
    flat_row("claude-sonnet-4", 3.0, 15.0, 1.25, 0.1, "Claude Sonnet 4"),
    flat_row("claude-haiku-4.5", 1.0, 5.0, 1.25, 0.1, "Claude Haiku 4.5"),
    flat_row("claude-haiku-5.5", 0.1, 0.5, 1.25, 0.1, "Claude Haiku 5.5"),
    flat_row("claude-haiku-5-5", 0.1, 0.5, 1.25, 0.1, "Claude Haiku 5.5"),
    flat_row(
        "aws.claude-opus-4.5",
        5.0,
        25.0,
        1.25,
        0.1,
        "Claude Opus 4.5",
    ),
    flat_row(
        "aws.claude-sonnet-4.5",
        3.0,
        15.0,
        1.25,
        0.1,
        "Claude Sonnet 4.5",
    ),
    flat_row(
        "aws.claude-sonnet-4",
        3.0,
        15.0,
        1.25,
        0.1,
        "Claude Sonnet 4",
    ),
    flat_row(
        "aws.claude-haiku-4.5",
        1.0,
        5.0,
        1.25,
        0.1,
        "Claude Haiku 4.5",
    ),
    flat_row("claude-fable-5.1", 10.0, 50.0, 1.25, 0.025, "Fable 5.1"),
    flat_row(
        "azure.claude-fable-5.1",
        10.0,
        50.0,
        1.25,
        0.025,
        "Fable 5.1",
    ),
    flat_row("qwen3.5", 0.39, 0.78, 1.0, 0.1, "Qwen 3.5"),
    flat_row("qwen3.5-baidu", 0.39, 0.78, 1.0, 0.1, "Qwen 3.5"),
    flat_row(
        "yuju-claude-opus-5-evaDaily",
        5.0,
        25.0,
        1.25,
        0.1,
        "Claude Opus 5",
    ),
    flat_row(
        "yuju-claude-opus-4.8-evaDaily",
        5.0,
        25.0,
        1.25,
        0.1,
        "Claude Opus 4.8",
    ),
    flat_row(
        "yuju-claude-opus-4.7-evaDaily",
        5.0,
        25.0,
        1.25,
        0.1,
        "Claude Opus 4.7",
    ),
    flat_row(
        "aws.claude-opus-4.8",
        5.0,
        25.0,
        1.25,
        0.1,
        "Claude Opus 4.8",
    ),
    flat_row("claude-opus-4-8", 5.0, 25.0, 1.25, 0.1, "Claude Opus 4.8"),
    flat_row(
        "us.anthropic.claude-opus-5-v1:0",
        5.0,
        25.0,
        1.25,
        0.1,
        "Claude Opus 5 (Bedrock)",
    ),
    flat_row(
        "us.anthropic.claude-sonnet-5-v1:0",
        3.0,
        15.0,
        1.25,
        0.1,
        "Claude Sonnet 5 (Bedrock)",
    ),
    flat_row(
        "us.anthropic.claude-opus-4-8-v1:0",
        5.0,
        25.0,
        1.25,
        0.1,
        "Claude Opus 4.8 (Bedrock)",
    ),
    flat_row(
        "aws.claude-opus-4.7",
        5.0,
        25.0,
        1.25,
        0.1,
        "Claude Opus 4.7",
    ),
    flat_row(
        "aws.claude-opus-4.7-nova04",
        5.0,
        25.0,
        1.25,
        0.1,
        "Claude Opus 4.7",
    ),
    flat_row("claude-opus-4-7", 5.0, 25.0, 1.25, 0.1, "Claude Opus 4.7"),
    flat_row(
        "us.anthropic.claude-opus-4-7-v1:0",
        5.0,
        25.0,
        1.25,
        0.1,
        "Claude Opus 4.7 (Bedrock)",
    ),
    flat_row(
        "us.anthropic.claude-opus-4-6-v1:0",
        5.0,
        25.0,
        1.25,
        0.1,
        "Claude Opus 4.6 (Bedrock)",
    ),
    flat_row(
        "us.anthropic.claude-sonnet-4-6-v1:0",
        3.0,
        15.0,
        1.25,
        0.1,
        "Claude Sonnet 4.6 (Bedrock)",
    ),
    flat_row(
        "us.anthropic.claude-sonnet-4-5-v1:0",
        3.0,
        15.0,
        1.25,
        0.1,
        "Claude Sonnet 4.5 (Bedrock)",
    ),
    flat_row(
        "us.anthropic.claude-opus-4-5-v1:0",
        5.0,
        25.0,
        1.25,
        0.1,
        "Claude Opus 4.5 (Bedrock)",
    ),
    flat_row(
        "us.anthropic.claude-haiku-4-5-v1:0",
        1.0,
        5.0,
        1.25,
        0.1,
        "Claude Haiku 4.5 (Bedrock)",
    ),
    flat_row(
        "us.anthropic.claude-sonnet-4-20250514-v1:0",
        3.0,
        15.0,
        1.25,
        0.1,
        "Claude Sonnet 4 (Bedrock)",
    ),
    flat_row(
        "openai.gpt-oss-120b-1:0",
        0.15,
        0.6,
        1.0,
        0.5,
        "GPT-OSS 120B (Bedrock)",
    ),
    flat_row(
        "openai.gpt-oss-20b-1:0",
        0.07,
        0.3,
        1.0,
        0.5,
        "GPT-OSS 20B (Bedrock)",
    ),
    flat_row("gpt-oss-120b", 0.037, 0.17, 1.0, 0.5, "GPT-OSS 120B"),
    flat_row("gpt-oss-20b", 0.03, 0.13, 1.0, 0.5, "GPT-OSS 20B"),
    flat_row(
        "aws.claude-opus-4.6",
        5.0,
        25.0,
        1.25,
        0.1,
        "Claude Opus 4.6",
    ),
    flat_row(
        "aws.claude-opus-4.6-b",
        5.0,
        25.0,
        1.25,
        0.1,
        "Claude Opus 4.6 (B)",
    ),
    flat_row(
        "vertex.claude-opus-4.6",
        5.0,
        25.0,
        1.25,
        0.1,
        "Claude Opus 4.6 (Vertex)",
    ),
    flat_row(
        "claude-opus-4-6-20250514",
        5.0,
        25.0,
        1.25,
        0.1,
        "Claude Opus 4.6",
    ),
    flat_row(
        "aws.claude-sonnet-4.6",
        3.0,
        15.0,
        1.25,
        0.1,
        "Claude Sonnet 4.6",
    ),
    flat_row(
        "claude-sonnet-4-6-20250514",
        3.0,
        15.0,
        1.25,
        0.1,
        "Claude Sonnet 4.6",
    ),
    flat_row(
        "claude-3-5-sonnet-20241022",
        3.0,
        15.0,
        1.25,
        0.1,
        "Claude 3.5 Sonnet",
    ),
    flat_row(
        "claude-3-opus-20240229",
        15.0,
        75.0,
        1.25,
        0.1,
        "Claude 3 Opus",
    ),
    flat_row(
        "claude-3-5-haiku-20241022",
        0.8,
        4.0,
        1.25,
        0.1,
        "Claude 3.5 Haiku",
    ),
    flat_row("gpt-4o", 2.5, 10.0, 1.0, 0.5, "GPT-4o"),
    flat_row("gpt-4o-mini", 0.15, 0.6, 1.0, 0.5, "GPT-4o Mini"),
    flat_row("gpt-4-turbo", 10.0, 30.0, 1.0, 0.5, "GPT-4 Turbo"),
    ModelRowSpec {
        id: "deepseek-flash",
        input: 0.15,
        output: 0.6,
        cache_write_mul: 1.0,
        cache_read_mul: 0.02,
        name: "DeepSeek V4.1 Flash",
        peak: Some(DEEPSEEK_V41_PEAK),
        context_tiers: &[],
    },
    flat_row(
        "deepseek-v4-pro",
        0.66,
        1.98,
        1.0,
        0.0333,
        "DeepSeek V4 Pro",
    ),
    ModelRowSpec {
        id: "deepseek-v4-flash",
        input: 0.15,
        output: 0.6,
        cache_write_mul: 1.0,
        cache_read_mul: 0.02,
        name: "DeepSeek V4 Flash",
        peak: Some(DEEPSEEK_V41_PEAK),
        context_tiers: &[],
    },
    flat_row(
        "deepseek-v4-flash-huawei",
        0.15,
        0.6,
        1.0,
        0.02,
        "DeepSeek V4 Flash (Huawei)",
    ),
    flat_row(
        "deepseek-v4-flash-tencent",
        0.15,
        0.6,
        1.0,
        0.02,
        "DeepSeek V4 Flash (Tencent)",
    ),
    flat_row(
        "deepseek-v4-flash-meituan",
        0.15,
        0.6,
        1.0,
        0.02,
        "DeepSeek V4 Flash (Meituan)",
    ),
    flat_row(
        "deepseek-v4-flash-azure",
        0.15,
        0.6,
        1.0,
        0.02,
        "DeepSeek V4 Flash (Azure)",
    ),
    flat_row(
        "deepseek-v4-pro-tencent",
        0.66,
        1.98,
        1.0,
        0.0333,
        "DeepSeek V4 Pro (Tencent)",
    ),
    flat_row(
        "deepseek-v4.1-flash",
        0.15,
        0.6,
        1.0,
        0.02,
        "DeepSeek V4.1 Flash",
    ),
    flat_row(
        "deepseek-v4-1-flash",
        0.15,
        0.6,
        1.0,
        0.02,
        "DeepSeek V4.1 Flash",
    ),
    flat_row(
        "deepseek-v4.1-flash-1017",
        0.15,
        0.6,
        1.0,
        0.02,
        "DeepSeek V4.1 Flash 1017",
    ),
    flat_row(
        "deepseek-v4.1-flash-baidu",
        0.15,
        0.6,
        1.0,
        0.02,
        "DeepSeek V4.1 Flash (Baidu)",
    ),
    flat_row(
        "deepseek-v4.1-flash-huawei",
        0.15,
        0.6,
        1.0,
        0.02,
        "DeepSeek V4.1 Flash (Huawei)",
    ),
    flat_row(
        "deepseek-v4.1-flash-m17",
        0.15,
        0.6,
        1.0,
        0.02,
        "DeepSeek V4.1 Flash (M17)",
    ),
    flat_row(
        "deepseek-v4-flash-vision-exp",
        0.15,
        0.6,
        1.0,
        0.02,
        "DeepSeek V4 Flash Vision Exp",
    ),
    flat_row("deepseek-v3.2", 0.28, 0.41, 1.0, 0.1, "DeepSeek V3.2"),
    flat_row("LongCat-2.5", 0.276, 1.105, 1.0, 0.02, "LongCat-2.5"),
    flat_row(
        "LongCat-Flash-Thinking-2601",
        0.0,
        0.0,
        0.0,
        0.0,
        "LongCat Flash",
    ),
    flat_row(
        "LongCat-Flash-Chat-2603",
        0.28,
        1.1,
        0.0,
        0.0,
        "LongCat Flash Chat",
    ),
    flat_row("qwen3.6-plus", 0.28, 1.66, 1.0, 0.1, "Qwen 3.6 Plus"),
    flat_row("qwen3.5-plus", 0.11, 0.66, 1.0, 0.1, "Qwen 3.5 Plus"),
    flat_row("qwen3.5-flash", 0.03, 0.28, 1.0, 0.1, "Qwen 3.5 Flash"),
    flat_row("qwen3-max", 0.35, 1.38, 1.0, 0.1, "Qwen3 Max"),
    flat_row(
        "qwen3-max-preview",
        0.861,
        3.441,
        1.0,
        0.1,
        "Qwen3 Max (Preview)",
    ),
    flat_row("qwen4-max", 1.5, 4.5, 1.25, 0.05, "Qwen4 Max"),
    flat_row("qwen3.8-max", 1.66, 4.97, 1.0, 0.125, "Qwen 3.8 Max"),
    flat_row("qwen3.7-plus", 0.83, 3.31, 1.0, 0.1, "Qwen 3.7 Plus"),
    flat_row("qwen3.8-flash", 0.11, 0.37, 1.0, 0.2, "Qwen 3.8 Flash"),
    flat_row(
        "qwen3.8-omni-flash",
        0.11,
        0.37,
        1.0,
        0.125,
        "Qwen 3.8 Omni Flash",
    ),
    flat_row("qwen3.8-27b", 0.41, 1.66, 1.0, 0.2, "Qwen 3.8 27B"),
    flat_row("qwen3-vl-plus", 0.14, 1.38, 1.0, 0.1, "Qwen3 VL Plus"),
    flat_row("qwen-mt-plus", 2.46, 7.37, 1.0, 0.1, "Qwen MT Plus"),
    flat_row("qwen3-vl-flash", 0.02, 0.21, 1.0, 0.1, "Qwen3 VL Flash"),
    flat_row("qwen3-coder-plus", 0.55, 2.21, 1.0, 0.1, "Qwen3 Coder Plus"),
    flat_row(
        "qwen3-coder-flash",
        0.14,
        0.55,
        1.0,
        0.1,
        "Qwen3 Coder Flash",
    ),
    flat_row("qwen-plus", 0.11, 0.28, 1.0, 0.1, "Qwen Plus"),
    flat_row("qwen-max", 0.33, 1.33, 1.0, 0.1, "Qwen Max"),
    flat_row("qwen-flash", 0.02, 0.21, 1.0, 0.1, "Qwen Flash"),
    flat_row("qwq-plus", 0.22, 0.55, 1.0, 0.1, "QwQ Plus"),
    flat_row("qvq-max", 1.1, 4.42, 1.0, 0.1, "QVQ Max"),
    flat_row("qvq-plus", 0.28, 0.69, 1.0, 0.1, "QVQ Plus"),
    flat_row("qwen-vl-max", 0.22, 0.55, 1.0, 0.1, "Qwen VL Max"),
    flat_row("qwen-vl-plus", 0.11, 0.28, 1.0, 0.1, "Qwen VL Plus"),
    flat_row("qwen-turbo", 0.04, 0.08, 1.0, 0.1, "Qwen Turbo"),
    flat_row("qwen-long", 0.07, 0.28, 1.0, 0.1, "Qwen Long"),
    flat_row("gemini-2.5-pro", 1.25, 10.0, 1.0, 0.25, "Gemini 2.5 Pro"),
    flat_row("gemini-2.5-flash", 0.15, 0.6, 1.0, 0.25, "Gemini 2.5 Flash"),
    flat_row(
        "gemini-2.5-flash-lite",
        0.1,
        0.4,
        1.0,
        0.25,
        "Gemini 2.5 Flash-Lite",
    ),
    flat_row(
        "gemini-2.0-flash-lite",
        0.075,
        0.3,
        1.0,
        0.25,
        "Gemini 2.0 Flash-Lite",
    ),
    flat_row(
        "gemini-3.1-flash-lite-preview",
        0.25,
        1.5,
        1.0,
        0.25,
        "Gemini 3.1 Flash-Lite",
    ),
    flat_row(
        "gemini-3.1-flash-lite",
        0.25,
        1.5,
        1.0,
        0.25,
        "Gemini 3.1 Flash-Lite",
    ),
    flat_row(
        "gemini-3.1-pro-preview",
        2.0,
        12.0,
        1.0,
        0.25,
        "Gemini 3.1 Pro",
    ),
    flat_row(
        "gemini-3-flash-preview",
        0.15,
        0.6,
        1.0,
        0.25,
        "Gemini 3 Flash",
    ),
    flat_row(
        "gemini-3.5-flash",
        1.49,
        8.95,
        1.0,
        0.25,
        "Gemini 3.5 Flash",
    ),
    flat_row(
        "gemini-3.6-flash",
        1.49,
        7.46,
        1.0,
        0.25,
        "Gemini 3.6 Flash",
    ),
    flat_row(
        "gemini-3.7-flash",
        0.75,
        3.75,
        1.0,
        0.25,
        "Gemini 3.7 Flash",
    ),
    flat_row("gemini-3.8-flash", 1.5, 7.5, 1.0, 0.25, "Gemini 3.8 Flash"),
    flat_row("gemini-4-argon", 2.0, 10.0, 1.0, 0.05, "Gemini 4 Argon"),
    flat_row("gemini-4-carbon", 2.0, 10.0, 1.0, 0.05, "Gemini 4 Carbon"),
    flat_row(
        "gemini-4-hydrogen",
        1.5,
        7.5,
        1.0,
        0.05,
        "Gemini 4 Hydrogen",
    ),
    flat_row(
        "gemini-3.5-flash-lite",
        0.3,
        2.49,
        1.0,
        0.25,
        "Gemini 3.5 Flash-Lite",
    ),
    flat_row(
        "gemini-3.1-flash-image-preview",
        0.25,
        1.5,
        1.0,
        0.25,
        "Gemini 3.1 Flash Image",
    ),
    flat_row(
        "gemini-3-pro-image-preview",
        2.5,
        12.0,
        1.0,
        0.25,
        "Gemini 3 Pro Image",
    ),
    flat_row(
        "gemini-2.5-flash-image",
        0.15,
        0.6,
        1.0,
        0.25,
        "Gemini 2.5 Flash Image",
    ),
    flat_row(
        "gemini-2.0-flash-preview-image-generation",
        0.1,
        0.4,
        1.0,
        0.25,
        "Gemini 2.0 Flash Image",
    ),
    flat_row("gpt-image-1.5", 0.0, 0.0, 0.0, 0.0, "GPT Image 1.5"),
    flat_row("gpt-image-2", 4.97, 29.83, 1.0, 0.1, "GPT Image 2"),
    flat_row(
        "gpt-image-2.5-sunburst",
        5.0,
        30.0,
        1.0,
        0.25,
        "GPT Image 2.5 Sunburst",
    ),
    flat_row("gpt-image-1", 0.0, 0.0, 0.0, 0.0, "GPT Image 1"),
    flat_row("gpt-image-1-mini", 0.0, 0.0, 0.0, 0.0, "GPT Image 1 Mini"),
    flat_row("dall-e-3", 0.0, 0.0, 0.0, 0.0, "DALL-E 3"),
];

// Entries declared after `gpt56_pricing_rows()` in `MODEL_PRICING`.
#[cfg(test)]
const MODEL_ROWS_AFTER_GPT56: &[ModelRowSpec] = &[
    ModelRowSpec {
        id: "gpt-5.5",
        input: 5.0,
        output: 30.0,
        cache_write_mul: 1.25,
        cache_read_mul: 0.1,
        name: "GPT-5.5",
        peak: None,
        context_tiers: GPT55_TIERS,
    },
    flat_row("gpt-5.4", 2.5, 15.0, 1.0, 0.1, "GPT-5.4"),
    flat_row("gpt-5.4-pro", 30.0, 180.0, 1.0, 0.1, "GPT-5.4 Pro"),
    flat_row("gpt-5.4-mini", 0.75, 4.5, 1.0, 0.1, "GPT-5.4 Mini"),
    flat_row("gpt-5.4-nano", 0.2, 1.25, 1.0, 0.1, "GPT-5.4 Nano"),
    flat_row("o3", 2.0, 8.0, 1.0, 0.5, "o3"),
    flat_row("o3-pro", 20.0, 80.0, 1.0, 0.5, "o3 Pro"),
    flat_row("o4-mini", 1.1, 4.4, 1.0, 0.5, "o4-mini"),
    flat_row("o3-mini", 1.1, 4.4, 1.0, 0.5, "o3-mini"),
    flat_row("gpt-4.1", 2.0, 8.0, 1.0, 0.5, "GPT-4.1"),
    flat_row("gpt-4.1-mini", 0.4, 1.6, 1.0, 0.25, "GPT-4.1 Mini"),
    flat_row("gpt-4.1-nano", 0.1, 0.4, 1.0, 0.25, "GPT-4.1 Nano"),
    flat_row("claude-opus-4-6", 5.0, 25.0, 1.25, 0.1, "Claude Opus 4.6"),
    flat_row(
        "claude-sonnet-4-6",
        3.0,
        15.0,
        1.25,
        0.1,
        "Claude Sonnet 4.6",
    ),
    flat_row("claude-haiku-4-5", 1.0, 5.0, 1.25, 0.1, "Claude Haiku 4.5"),
    flat_row(
        "claude-haiku-4-5-20251001",
        1.0,
        5.0,
        1.25,
        0.1,
        "Claude Haiku 4.5",
    ),
    flat_row("claude-opus-4-5", 5.0, 25.0, 1.25, 0.1, "Claude Opus 4.5"),
    flat_row(
        "claude-sonnet-4-5",
        3.0,
        15.0,
        1.25,
        0.1,
        "Claude Sonnet 4.5",
    ),
    flat_row(
        "claude-sonnet-4-5-20250929",
        3.0,
        15.0,
        1.25,
        0.1,
        "Claude Sonnet 4.5",
    ),
    flat_row(
        "claude-opus-4-20250514",
        15.0,
        75.0,
        1.25,
        0.1,
        "Claude Opus 4",
    ),
    flat_row(
        "claude-sonnet-4-20250514",
        3.0,
        15.0,
        1.25,
        0.1,
        "Claude Sonnet 4",
    ),
    flat_row("MiniMax-M3", 0.3, 1.2, 1.0, 0.2, "MiniMax M3"),
    flat_row(
        "MiniMax-M3.1-Flash",
        0.15,
        0.6,
        1.0,
        0.1,
        "MiniMax M3.1 Flash",
    ),
    flat_row("MiniMax-M4", 0.8, 3.1, 1.0, 0.0625, "MiniMax M4"),
    flat_row("MiniMax-M2", 0.3, 1.2, 1.0, 0.1, "MiniMax M2"),
    flat_row("MiniMax-M2.1", 0.3, 1.2, 1.0, 0.1, "MiniMax M2.1"),
    flat_row(
        "MiniMax-M2.1-highspeed",
        0.3,
        2.4,
        1.0,
        0.1,
        "MiniMax M2.1 HS",
    ),
    flat_row("MiniMax-M2.5", 0.3, 1.2, 1.0, 0.1, "MiniMax M2.5"),
    flat_row(
        "MiniMax-M2.5-highspeed",
        0.3,
        1.2,
        1.0,
        0.1,
        "MiniMax M2.5 HS",
    ),
    flat_row("MiniMax-M2.7", 0.3, 1.2, 1.0, 0.1, "MiniMax M2.7"),
    flat_row(
        "MiniMax-M2.7-highspeed",
        0.3,
        1.2,
        1.0,
        0.1,
        "MiniMax M2.7 HS",
    ),
    flat_row("M2-her", 0.3, 1.2, 1.0, 0.1, "MiniMax M2-her"),
    flat_row("mimo-v2.6-flash", 0.14, 0.28, 1.0, 0.02, "MiMo V2.6 Flash"),
    flat_row("mimo-v2.6-pro", 0.41, 0.83, 1.0, 0.0083, "MiMo V2.6 Pro"),
    flat_row("glm-5.3", 3.45, 13.81, 1.0, 0.1, "GLM-5.3"),
    flat_row("glm-5.3-flash", 0.11, 0.39, 1.0, 0.29, "GLM-5.3 Flash"),
    flat_row("glm-5.2", 3.45, 13.81, 1.0, 0.1, "GLM-5.2"),
    flat_row("glm-5.1", 3.45, 13.81, 1.0, 0.1, "GLM-5.1"),
    flat_row("glm-5.1-huawei", 3.45, 13.81, 1.0, 0.1, "GLM-5.1 (Huawei)"),
    flat_row("glm-5", 3.45, 13.81, 1.0, 0.1, "GLM-5"),
    flat_row("glm-5v-turbo", 0.69, 3.04, 1.0, 0.1, "GLM-5V Turbo"),
    flat_row("glm-5-turbo", 0.69, 3.04, 1.0, 0.1, "GLM-5 Turbo"),
    flat_row("glm-4.7", 0.69, 0.69, 1.0, 0.1, "GLM-4.7"),
    flat_row("glm-4.7-flash", 0.0605, 0.4, 1.0, 0.1, "GLM-4.7 Flash"),
    flat_row("glm-4.5-air", 0.28, 1.1, 1.0, 0.1, "GLM-4.5 Air"),
    flat_row("glm-4.5-flash", 0.0, 0.0, 0.0, 0.0, "GLM-4.5 Flash"),
    flat_row(
        "Doubao-Seed-2.0-pro",
        0.55,
        2.21,
        1.0,
        0.1,
        "Doubao Seed 2.0 Pro",
    ),
    flat_row(
        "doubao-seed-2-1-pro-260628",
        1.1,
        2.76,
        1.0,
        0.1,
        "Doubao Seed 2.1 Pro",
    ),
    flat_row(
        "Doubao-Seed-2.0-lite",
        0.04,
        0.14,
        1.0,
        0.1,
        "Doubao Seed 2.0 Lite",
    ),
    flat_row(
        "Doubao-Seed-2.0-mini",
        0.02,
        0.06,
        1.0,
        0.1,
        "Doubao Seed 2.0 Mini",
    ),
    flat_row(
        "doubao-seed-1-6-vision-250815",
        0.11,
        1.1,
        1.0,
        0.1,
        "Doubao Seed 1.6 Vision",
    ),
    flat_row("mistral-large-4-0", 0.7, 2.1, 1.0, 0.1, "Mistral Large 4"),
    flat_row(
        "mistral-large-latest",
        0.5,
        1.5,
        1.0,
        0.1,
        "Mistral Large 3",
    ),
    flat_row(
        "mistral-small-latest",
        0.15,
        0.6,
        1.0,
        0.1,
        "Mistral Small 4",
    ),
    flat_row("step-5-preview", 1.0, 2.7, 1.0, 0.1, "Step 5 Preview"),
    flat_row(
        "mistral-medium-3.5-128b",
        1.5,
        7.5,
        1.0,
        0.1,
        "Mistral Medium 3.5",
    ),
    flat_row(
        "mistral-medium-3-instruct",
        0.4,
        2.0,
        1.0,
        0.1,
        "Mistral Medium 3",
    ),
    flat_row("grok-3", 3.0, 15.0, 1.0, 0.1, "Grok 3"),
    flat_row("grok-3-mini", 0.3, 0.5, 1.0, 0.1, "Grok 3 Mini"),
    flat_row("grok-4.7", 2.0, 6.0, 1.0, 0.25, "Grok 4.7"),
    flat_row("aws.grok-4.7", 2.0, 6.0, 1.0, 0.25, "Grok 4.7"),
    flat_row("grok-4.6", 2.0, 6.0, 1.0, 0.25, "Grok 4.6"),
    flat_row("grok-4.20", 1.25, 2.5, 1.0, 0.1, "Grok 4.20"),
    flat_row("grok-4.1-fast", 0.2, 0.5, 1.0, 0.1, "Grok 4.1 Fast"),
    flat_row("muse-spark-1.3", 1.25, 4.25, 1.0, 0.12, "Muse Spark 1.3"),
    flat_row(
        "muse-spark-1.3-contributor",
        0.1,
        0.2,
        1.0,
        0.02,
        "Muse Spark 1.3 (Contributor)",
    ),
    flat_row("muse-spark-1.2", 1.25, 4.25, 1.0, 0.12, "Muse Spark 1.2"),
    flat_row(
        "muse-spark-1.2-contributor",
        0.1,
        0.2,
        1.0,
        0.02,
        "Muse Spark 1.2 (Contributor)",
    ),
    ModelRowSpec {
        id: "muse-ember-1.0",
        input: 0.1,
        output: 0.5,
        cache_write_mul: 1.0,
        cache_read_mul: 0.04,
        name: "Muse Ember 1.0",
        peak: None,
        context_tiers: MUSE_EMBER_TIERS,
    },
    flat_row("kimi-k3", 2.76, 13.81, 1.0, 0.1, "Kimi K3"),
    flat_row("kimi-k3.1-pro", 2.0, 10.0, 1.0, 0.1, "Kimi K3.1 Pro"),
    flat_row("kimi-k2.6", 0.6, 2.8, 1.0, 0.1, "Kimi K2.6"),
    flat_row("kimi-k2-instruct-0905", 0.6, 2.5, 1.0, 0.1, "Kimi K2 0905"),
    flat_row("kimi-k2.7-code", 0.95, 4.0, 1.0, 0.2, "Kimi K2.7 Code"),
    flat_row(
        "kimi-k2.7-code-highspeed",
        0.95,
        8.0,
        1.0,
        0.2,
        "Kimi K2.7 Code (Highspeed)",
    ),
    flat_row(
        "hy4-preview",
        0.829,
        2.486,
        1.0,
        0.05,
        "Hunyuan HY4 Preview",
    ),
    flat_row("hy4", 0.829, 2.486, 1.0, 0.05, "Hunyuan Hy4"),
    flat_row("hy3-preview", 0.166, 0.553, 1.0, 0.1, "Hunyuan HY3 Preview"),
    flat_row("hy3", 0.132, 0.528, 1.0, 0.25, "Hunyuan Hy3"),
    flat_row("inkling-2-small", 0.3, 1.0, 1.0, 0.1, "Inkling 2 Small"),
];

#[cfg(test)]
const QWEN_ROWS: &[QwenRowSpec] = &[
    QwenRowSpec {
        id: "qwen3.6-plus",
        input: &[(256000, 2.0), (1000000, 8.0)],
        output: &[(256000, 12.0), (1000000, 48.0)],
        cache_write_mul: None,
    },
    QwenRowSpec {
        id: "qwen3.5-plus",
        input: &[(128000, 0.8), (256000, 2.0), (1000000, 4.0)],
        output: &[(128000, 4.8), (256000, 12.0), (1000000, 24.0)],
        cache_write_mul: None,
    },
    QwenRowSpec {
        id: "qwen3.5-flash",
        input: &[(128000, 0.2), (256000, 0.8), (1000000, 1.2)],
        output: &[(128000, 2.0), (256000, 8.0), (1000000, 12.0)],
        cache_write_mul: None,
    },
    QwenRowSpec {
        id: "qwen3-max",
        input: &[(32000, 2.5), (128000, 4.0), (252000, 7.0)],
        output: &[(32000, 10.0), (128000, 16.0), (252000, 28.0)],
        cache_write_mul: None,
    },
    QwenRowSpec {
        id: "qwen-plus",
        input: &[(128000, 0.8), (256000, 2.4), (1000000, 4.8)],
        output: &[(128000, 2.0), (256000, 20.0), (1000000, 48.0)],
        cache_write_mul: None,
    },
    QwenRowSpec {
        id: "qwen-flash",
        input: &[(128000, 0.15), (256000, 0.6), (1000000, 1.2)],
        output: &[(128000, 1.5), (256000, 6.0), (1000000, 12.0)],
        cache_write_mul: None,
    },
    QwenRowSpec {
        id: "qwen3-vl-plus",
        input: &[(32000, 1.0), (128000, 1.5), (256000, 3.0)],
        output: &[(32000, 10.0), (128000, 15.0), (256000, 30.0)],
        cache_write_mul: None,
    },
    QwenRowSpec {
        id: "qwen3-vl-flash",
        input: &[(32000, 0.15), (128000, 0.3), (256000, 0.6)],
        output: &[(32000, 1.5), (128000, 3.0), (256000, 6.0)],
        cache_write_mul: None,
    },
    QwenRowSpec {
        id: "qwen3-coder-plus",
        input: &[(32000, 4.0), (128000, 6.0), (256000, 10.0), (1000000, 20.0)],
        output: &[
            (32000, 16.0),
            (128000, 24.0),
            (256000, 40.0),
            (1000000, 200.0),
        ],
        cache_write_mul: None,
    },
    QwenRowSpec {
        id: "qwen3-coder-flash",
        input: &[(32000, 1.0), (128000, 1.5), (256000, 2.5), (1000000, 5.0)],
        output: &[(32000, 4.0), (128000, 6.0), (256000, 10.0), (1000000, 25.0)],
        cache_write_mul: None,
    },
    QwenRowSpec {
        id: "qwq-plus",
        input: &[(1000000, 1.6)],
        output: &[(1000000, 4.0)],
        cache_write_mul: None,
    },
    QwenRowSpec {
        id: "qvq-max",
        input: &[(1000000, 8.0)],
        output: &[(1000000, 32.0)],
        cache_write_mul: None,
    },
    QwenRowSpec {
        id: "qvq-plus",
        input: &[(1000000, 2.0)],
        output: &[(1000000, 5.0)],
        cache_write_mul: None,
    },
    QwenRowSpec {
        id: "qwen-max",
        input: &[(1000000, 2.4)],
        output: &[(1000000, 9.6)],
        cache_write_mul: None,
    },
    QwenRowSpec {
        id: "qwen-turbo",
        input: &[(1000000, 0.3)],
        output: &[(1000000, 0.6)],
        cache_write_mul: None,
    },
    QwenRowSpec {
        id: "qwen-long",
        input: &[(1000000, 0.5)],
        output: &[(1000000, 2.0)],
        cache_write_mul: None,
    },
    QwenRowSpec {
        id: "qwen-vl-max",
        input: &[(1000000, 1.6)],
        output: &[(1000000, 4.0)],
        cache_write_mul: None,
    },
    QwenRowSpec {
        id: "qwen-vl-plus",
        input: &[(1000000, 0.8)],
        output: &[(1000000, 2.0)],
        cache_write_mul: None,
    },
    QwenRowSpec {
        id: "deepseek-v3.2",
        input: &[(1000000, 2.0)],
        output: &[(1000000, 3.0)],
        cache_write_mul: None,
    },
    QwenRowSpec {
        id: "deepseek-v4-flash-huawei",
        input: &[(1000000, 1.1)],
        output: &[(1000000, 4.4)],
        cache_write_mul: None,
    },
    QwenRowSpec {
        id: "hy3-preview",
        input: &[(16000, 1.2), (32000, 1.6), (256000, 2.0)],
        output: &[(16000, 4.0), (32000, 6.4), (256000, 8.0)],
        cache_write_mul: None,
    },
    QwenRowSpec {
        id: "hy4-preview",
        input: &[(1000000, 6.0)],
        output: &[(1000000, 18.0)],
        cache_write_mul: None,
    },
    QwenRowSpec {
        id: "deepseek-r1",
        input: &[(1000000, 4.0)],
        output: &[(1000000, 16.0)],
        cache_write_mul: Some(1.0),
    },
    QwenRowSpec {
        id: "glm-5v-turbo",
        input: &[(32000, 5.0), (1000000, 7.0)],
        output: &[(32000, 22.0), (1000000, 26.0)],
        cache_write_mul: None,
    },
    QwenRowSpec {
        id: "_default",
        input: &[(128000, 0.8), (256000, 2.0), (1000000, 4.0)],
        output: &[(128000, 4.8), (256000, 12.0), (1000000, 24.0)],
        cache_write_mul: Some(1.0),
    },
];

#[cfg(test)]
fn row_spec_to_value(spec: &ModelRowSpec) -> Value {
    let mut obj = Map::new();
    obj.insert("input".into(), json!(spec.input));
    obj.insert("output".into(), json!(spec.output));
    obj.insert("cacheWriteMul".into(), json!(spec.cache_write_mul));
    obj.insert("cacheReadMul".into(), json!(spec.cache_read_mul));
    obj.insert("name".into(), Value::String(spec.name.into()));
    if let Some(peak) = spec.peak {
        let windows: Vec<Value> = peak.windows.iter().map(|(s, e)| json!([s, e])).collect();
        obj.insert(
            "peak".into(),
            json!({
                "mul": peak.mul,
                "windows": windows,
                "tz_offset": peak.tz_offset,
                "weekdays": peak.weekdays,
                "effective_from": peak.effective_from,
            }),
        );
    }
    if !spec.context_tiers.is_empty() {
        let tiers: Vec<Value> = spec
            .context_tiers
            .iter()
            .map(|t| {
                json!({
                    "id": t.id,
                    "maxPromptTokens": t.max_prompt_tokens,
                    "input": t.input,
                    "output": t.output,
                    "cacheWriteMul": t.cache_write_mul,
                    "cacheReadMul": t.cache_read_mul,
                })
            })
            .collect();
        obj.insert("contextTiers".into(), Value::Array(tiers));
    }
    Value::Object(obj)
}

#[cfg(test)]
fn load_gpt56_pricing_rows(path: &str) -> CoreUtilsResult<Map<String, Value>> {
    let raw = fs::read_to_string(path).map_err(|e| {
        CoreUtilsError::os_error(format!("failed to read OpenAI contract {path}: {e}"))
    })?;
    let template: Value = serde_json::from_str(&raw).map_err(|e| {
        CoreUtilsError::value_error(format!("invalid OpenAI contract JSON {path}: {e}"))
    })?;
    let contract = template
        .get("contract")
        .and_then(Value::as_object)
        .ok_or_else(|| CoreUtilsError::value_error("OpenAI contract missing `contract` object"))?;
    let models = contract
        .get("models")
        .and_then(Value::as_object)
        .ok_or_else(|| CoreUtilsError::value_error("OpenAI contract missing `models` object"))?;
    let ctx_window = contract
        .get("context_window")
        .and_then(Value::as_i64)
        .unwrap_or(1_050_000);
    let threshold = contract
        .get("long_context_threshold")
        .and_then(Value::as_i64)
        .unwrap_or(272_000);
    let cache_write_mul = contract
        .get("cache_write_mul")
        .and_then(Value::as_f64)
        .unwrap_or(1.0);
    let default_cache_read_mul = contract
        .get("cache_read_mul")
        .and_then(Value::as_f64)
        .unwrap_or(0.1);

    let mut rows = Map::new();
    for (model_id, spec_val) in models {
        let Some(spec) = spec_val.as_object() else {
            continue;
        };
        let input_price = spec.get("input").and_then(Value::as_f64).unwrap_or(0.0);
        let output_price = spec.get("output").and_then(Value::as_f64).unwrap_or(0.0);
        let cache_read_mul = if input_price > 0.0 {
            spec.get("cached_input")
                .and_then(Value::as_f64)
                .map_or(default_cache_read_mul, |c| c / input_price)
        } else {
            default_cache_read_mul
        };
        let name = spec.get("name").and_then(Value::as_str).unwrap_or("");
        rows.insert(
            model_id.clone(),
            json!({
                "input": input_price,
                "output": output_price,
                "cacheWriteMul": cache_write_mul,
                "cacheReadMul": cache_read_mul,
                "name": name,
                "contextTiers": [
                    {
                        "id": format!("ctx_le_{threshold}"),
                        "maxPromptTokens": threshold,
                        "input": input_price,
                        "output": output_price,
                        "cacheWriteMul": cache_write_mul,
                        "cacheReadMul": cache_read_mul,
                    },
                    {
                        "id": format!("ctx_gt_{threshold}"),
                        "maxPromptTokens": ctx_window,
                        "input": input_price * 2.0,
                        "output": output_price * 1.5,
                        "cacheWriteMul": cache_write_mul,
                        "cacheReadMul": cache_read_mul,
                    }
                ]
            }),
        );
    }
    Ok(rows)
}

#[cfg(test)]
pub fn static_tables_json(openai_contract_path: Option<&str>) -> CoreUtilsResult<Value> {
    let mut model_pricing = Map::new();
    for spec in MODEL_ROWS_BEFORE_GPT56 {
        model_pricing.insert(spec.id.into(), row_spec_to_value(spec));
    }
    if let Some(path) = openai_contract_path.filter(|p| !p.is_empty()) {
        for (k, v) in load_gpt56_pricing_rows(path)? {
            model_pricing.insert(k, v);
        }
    }
    for spec in MODEL_ROWS_AFTER_GPT56 {
        model_pricing.insert(spec.id.into(), row_spec_to_value(spec));
    }

    let mut qwen_pricing = Map::new();
    for spec in QWEN_ROWS {
        let mut obj = Map::new();
        let inp: Vec<Value> = spec.input.iter().map(|(t, p)| json!([t, p])).collect();
        let out: Vec<Value> = spec.output.iter().map(|(t, p)| json!([t, p])).collect();
        obj.insert("input".into(), Value::Array(inp));
        obj.insert("output".into(), Value::Array(out));
        if let Some(cwm) = spec.cache_write_mul {
            obj.insert("cacheWriteMul".into(), json!(cwm));
        }
        qwen_pricing.insert(spec.id.into(), Value::Object(obj));
    }

    let mut display_rates = Map::new();
    for (currency, rate) in DEFAULT_USD_DISPLAY_RATES {
        display_rates.insert((*currency).into(), json!(rate));
    }

    Ok(json!({
        "default_usd_cny_rate": DEFAULT_USD_CNY_RATE,
        "default_usd_display_rates": display_rates,
        "model_pricing": model_pricing,
        "qwen_pricing_cny": qwen_pricing,
    }))
}

pub fn canonical_model_id(model_id: &str) -> &str {
    if model_id == "deepseek-v4-1-flash" {
        "deepseek-v4.1-flash"
    } else {
        model_id
    }
}

pub fn fold_dated_model_id(model_id: &str) -> &str {
    // Support ISO `-YYYY-MM-DD` snapshots (e.g. `gpt-5.4-2026-03-05`, `o3-2025-04-16`).
    let bytes = model_id.as_bytes();
    if bytes.len() > 11 {
        let split = bytes.len() - 11;
        let tail = &bytes[split..];
        if tail[0] == b'-'
            && tail[5] == b'-'
            && tail[8] == b'-'
            && tail[1..5].iter().all(u8::is_ascii_digit)
            && tail[6..8].iter().all(u8::is_ascii_digit)
            && tail[9..11].iter().all(u8::is_ascii_digit)
        {
            return &model_id[..split];
        }
    }
    match model_id.rsplit_once('-') {
        Some((prefix, suffix))
            if (suffix.len() == 4 || suffix.len() == 8)
                && suffix.bytes().all(|b| b.is_ascii_digit()) =>
        {
            prefix
        }
        _ => model_id,
    }
}

pub fn model_lookup_keys(model_id: &str) -> Vec<String> {
    let canonical = canonical_model_id(model_id);
    let folded = fold_dated_model_id(canonical);
    if folded != canonical {
        vec![canonical.to_owned(), folded.to_owned()]
    } else {
        vec![canonical.to_owned()]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dated_suffix_folding_matches_contract() {
        assert_eq!(
            fold_dated_model_id("deepseek-v4-pro-0813"),
            "deepseek-v4-pro"
        );
        assert_eq!(
            fold_dated_model_id("claude-haiku-4-5-20251001"),
            "claude-haiku-4-5"
        );
        assert_eq!(
            fold_dated_model_id("deepseek-v4-pro-tencent"),
            "deepseek-v4-pro-tencent"
        );
        assert_eq!(fold_dated_model_id("model-12345"), "model-12345");
        assert_eq!(
            model_lookup_keys("deepseek-v4-1-flash"),
            vec!["deepseek-v4.1-flash".to_owned()]
        );
        assert_eq!(
            model_lookup_keys("deepseek-v4-pro-0813"),
            vec![
                "deepseek-v4-pro-0813".to_owned(),
                "deepseek-v4-pro".to_owned()
            ]
        );
    }

    #[test]
    fn static_tables_satisfy_pricing_invariants_and_exclude_retired_deepseek_names() {
        let tables = static_tables_json(None).expect("static tables");

        // Display rates must include USD baseline and CNY matching default_usd_cny_rate.
        let usd_cny = tables["default_usd_cny_rate"].as_f64().expect("usd_cny");
        assert!(usd_cny.is_finite() && usd_cny > 0.0);
        let display_rates = tables["default_usd_display_rates"]
            .as_object()
            .expect("display rates");
        assert_eq!(display_rates["USD"], json!(1.0));
        assert_eq!(display_rates["CNY"], json!(usd_cny));
        for (currency, rate) in display_rates {
            let v = rate.as_f64().expect("rate f64");
            assert!(
                v.is_finite() && v > 0.0,
                "invalid display rate for {currency}: {v}"
            );
        }

        // Retired DeepSeek aliases must never appear in static pricing tables.
        let models = tables["model_pricing"].as_object().expect("models object");
        assert!(!models.is_empty());
        assert!(!models.contains_key("deepseek-chat"));
        assert!(!models.contains_key("deepseek-reasoner"));

        // Every model row must carry finite non-negative pricing rates, a display name,
        // and (where present) valid monotonic context tiers and peak schedules.
        for (model_id, row) in models {
            assert!(!model_id.is_empty());
            let obj = row.as_object().expect("model row object");
            assert!(
                !obj["name"].as_str().unwrap_or("").is_empty(),
                "{model_id} missing name"
            );
            for rate_field in ["input", "output", "cacheWriteMul", "cacheReadMul"] {
                let val = obj
                    .get(rate_field)
                    .and_then(Value::as_f64)
                    .unwrap_or_else(|| panic!("{model_id} missing numeric {rate_field}"));
                assert!(
                    val.is_finite() && val >= 0.0,
                    "{model_id}.{rate_field} invalid: {val}"
                );
            }
            if let Some(tiers) = obj.get("contextTiers") {
                let tier_arr = tiers
                    .as_array()
                    .unwrap_or_else(|| panic!("{model_id}.contextTiers must be array"));
                assert!(
                    tier_arr.len() >= 2,
                    "{model_id} contextTiers should define multiple bands"
                );
                let mut prev_max = 0_i64;
                let mut prev_input = -1.0_f64;
                for tier in tier_arr {
                    assert!(
                        !tier["id"].as_str().unwrap_or("").is_empty(),
                        "{model_id} tier missing id"
                    );
                    let max_tok = tier["maxPromptTokens"].as_i64().expect("maxPromptTokens");
                    assert!(
                        max_tok > prev_max,
                        "{model_id} contextTiers not strictly monotonic: {max_tok} <= {prev_max}"
                    );
                    prev_max = max_tok;
                    for rf in ["input", "output", "cacheWriteMul", "cacheReadMul"] {
                        let rv = tier[rf].as_f64().expect("tier rate");
                        assert!(rv.is_finite() && rv >= 0.0);
                    }
                    let tier_in = tier["input"].as_f64().unwrap();
                    assert!(
                        tier_in >= prev_input,
                        "{model_id} higher context tier input price decreased: {tier_in} < {prev_input}"
                    );
                    prev_input = tier_in;
                }
            }
            if let Some(peak) = obj.get("peak") {
                let mul = peak["mul"].as_f64().expect("peak mul");
                assert!(mul.is_finite() && mul > 1.0, "{model_id} peak mul={mul}");
                let eff = peak["effective_from"].as_i64().expect("effective_from");
                assert!(eff > 0);
                let windows = peak["windows"].as_array().expect("windows");
                assert!(!windows.is_empty());
                for w in windows {
                    let pair = w.as_array().expect("window pair");
                    assert_eq!(pair.len(), 2);
                    let start = pair[0].as_i64().unwrap();
                    let end = pair[1].as_i64().unwrap();
                    assert!((0..24).contains(&start) && (1..=24).contains(&end) && start < end);
                }
                let weekdays = peak["weekdays"].as_array().expect("weekdays");
                assert!(!weekdays.is_empty());
                for day in weekdays {
                    let d = day.as_i64().unwrap();
                    assert!((0..=6).contains(&d));
                }
            }
        }

        // Spot-check key structural entries without pinning brittle global counts.
        assert_eq!(
            models["deepseek-flash"]["peak"]["effective_from"],
            json!(1_786_900_800)
        );
        assert!(models["gpt-5.5"]["contextTiers"]
            .as_array()
            .is_some_and(|tiers| tiers.len() >= 2));

        // Every Qwen CNY pricing entry must have monotonic positive threshold bands and valid rates.
        let qwen = tables["qwen_pricing_cny"].as_object().expect("qwen object");
        assert!(!qwen.is_empty());
        assert_eq!(qwen["_default"]["cacheWriteMul"], json!(1.0));
        for (model_id, row) in qwen {
            for side in ["input", "output"] {
                let bands = row[side]
                    .as_array()
                    .unwrap_or_else(|| panic!("qwen {model_id}.{side} missing array"));
                assert!(!bands.is_empty());
                let mut prev_threshold = 0_i64;
                for band in bands {
                    let pair = band.as_array().expect("band pair");
                    assert_eq!(pair.len(), 2);
                    let threshold = pair[0].as_i64().expect("threshold");
                    let price = pair[1].as_f64().expect("price");
                    assert!(
                        threshold > prev_threshold,
                        "qwen {model_id}.{side} threshold not monotonic: {threshold} <= {prev_threshold}"
                    );
                    assert!(price.is_finite() && price >= 0.0);
                    prev_threshold = threshold;
                }
            }
            if let Some(cwm) = row.get("cacheWriteMul") {
                let v = cwm.as_f64().expect("cacheWriteMul");
                assert!(v.is_finite() && v >= 0.0);
            }
        }
    }

    #[test]
    fn gpt56_contract_rows_expand_tiered_pricing_and_reject_corrupt_contract() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let contract = tmp.path().join("openai.json");
        fs::write(
            &contract,
            serde_json::to_vec(&json!({
                "contract": {
                    "context_window": 1_000_000,
                    "long_context_threshold": 256_000,
                    "cache_write_mul": 1.25,
                    "cache_read_mul": 0.1,
                    "models": {
                        "gpt-5.6-pro": {
                            "name": "GPT-5.6 Pro",
                            "input": 4.0,
                            "output": 20.0,
                            "cached_input": 0.4
                        },
                        "gpt-5.6-free": {
                            "name": "GPT-5.6 Free",
                            "input": 0.0,
                            "output": 0.0
                        }
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let tables = static_tables_json(Some(contract.to_str().unwrap())).expect("loaded");
        let models = tables["model_pricing"].as_object().unwrap();
        let pro = models
            .get("gpt-5.6-pro")
            .expect("gpt-5.6-pro should be loaded");
        assert_eq!(pro["input"], json!(4.0));
        assert_eq!(pro["output"], json!(20.0));
        assert_eq!(pro["cacheReadMul"], json!(0.1));
        assert_eq!(pro["cacheWriteMul"], json!(1.25));
        let tiers = pro["contextTiers"].as_array().expect("contextTiers");
        assert_eq!(tiers.len(), 2);
        assert_eq!(tiers[0]["id"], json!("ctx_le_256000"));
        assert_eq!(tiers[0]["maxPromptTokens"], json!(256_000));
        assert_eq!(tiers[0]["input"], json!(4.0));
        assert_eq!(tiers[1]["id"], json!("ctx_gt_256000"));
        assert_eq!(tiers[1]["maxPromptTokens"], json!(1_000_000));
        assert_eq!(tiers[1]["input"], json!(8.0));
        assert_eq!(tiers[1]["output"], json!(30.0));

        // Zero-input model falls back to default_cache_read_mul without division by zero.
        let free = models
            .get("gpt-5.6-free")
            .expect("gpt-5.6-free should be loaded");
        assert_eq!(free["cacheReadMul"], json!(0.1));

        // Missing `contract` key fails with ValueError.
        let missing_contract = tmp.path().join("no_contract.json");
        fs::write(&missing_contract, b"{}").unwrap();
        let no_contract_err =
            static_tables_json(Some(missing_contract.to_str().unwrap())).unwrap_err();
        assert_eq!(no_contract_err.error_type, "ValueError");
        assert!(no_contract_err
            .message
            .contains("missing `contract` object"));

        // Corrupt JSON contract must surface an explicit ValueError.
        let bad = tmp.path().join("broken.json");
        fs::write(&bad, b"{not valid json").unwrap();
        let err = static_tables_json(Some(bad.to_str().unwrap())).unwrap_err();
        assert_eq!(err.error_type, "ValueError");
        assert!(err.message.contains("invalid OpenAI contract JSON"));

        // Missing contract file must surface OSError.
        let missing = tmp.path().join("nope.json");
        let missing_err = static_tables_json(Some(missing.to_str().unwrap())).unwrap_err();
        assert_eq!(missing_err.error_type, "OSError");
        assert!(missing_err
            .message
            .contains("failed to read OpenAI contract"));
    }
}
