#![forbid(unsafe_code)]
//! Bounded log-compression prompt builder and markdown fence stripper
//! (`lib/logging_pkg/log_compression.py`).

use crate::error::{RpcError, RpcResult};
use crate::logging_pkg::common::truncate_chars;
use regex::Regex;
use serde_json::{json, Value};
use std::sync::OnceLock;

const SYSTEM_PROMPT: &str = concat!(
    "你是一个**日志压缩器**。你的唯一任务是把冗长的日志/终端输出压缩为更精简的版本，同时不丢失任何有意义的信息。\n\n",
    "## 压缩规则（按优先级）\n",
    "1. **合并重复**：同一条消息因多个 worker/rank/GPU/进程而重复多次 → 只保留一条有代表性的，在行尾标注 `  ×N`\n",
    "   - 如果不同 rank 的值不同（如耗时、端口），保留一条代表值即可\n",
    "2. **去除纯噪音**：删除空行、纯分隔线、下载进度条和无关 DEBUG 噪音。\n",
    "3. **保留所有有意义的信息**：完整保留 ERROR、WARNING、关键 INFO、版本、模型和硬件信息。\n",
    "4. **去掉无意义的日志时间戳前缀**，但保留有分析价值的耗时信息。\n",
    "5. 直接输出压缩后的纯文本，不要代码块、解释、总结或标题。"
);

fn fence_open_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^```[^\n]*\n").expect("fence_open_re"))
}

fn fence_close_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\n```\s*$").expect("fence_close_re"))
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "logging_pkg.compression_prepare" => {
            let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
            let max_input_chars = payload
                .get("max_input_chars")
                .and_then(Value::as_u64)
                .unwrap_or(60_000) as usize;
            let trimmed = text.trim();
            let bounded = if trimmed.chars().count() > max_input_chars {
                format!(
                    "{}\n... [truncated]",
                    truncate_chars(trimmed, max_input_chars)
                )
            } else {
                trimmed.to_string()
            };
            let char_len = bounded.chars().count();
            let max_tokens = (char_len / 2 + 2000).min(16_000);
            Ok(json!({
                "messages": [
                    { "role": "system", "content": SYSTEM_PROMPT },
                    { "role": "user", "content": bounded },
                ],
                "max_tokens": max_tokens,
            }))
        }
        "logging_pkg.compression_clean" => {
            let raw = payload.get("content").and_then(Value::as_str).unwrap_or("");
            let mut content = raw.trim().to_string();
            if content.starts_with("```") {
                content = fence_open_re().replace(&content, "").into_owned();
                content = fence_close_re().replace(&content, "").trim().to_string();
            }
            Ok(Value::String(content))
        }
        _ => Err(RpcError::value_error(format!(
            "unknown compression op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepares_and_strips_fences() {
        let prep = dispatch(
            "logging_pkg.compression_prepare",
            &json!({"text": "  verbose  ", "max_input_chars": 60000}),
        )
        .unwrap();
        assert_eq!(prep["messages"][1]["content"], "verbose");
        assert_eq!(prep["max_tokens"], 2003);

        let cleaned = dispatch(
            "logging_pkg.compression_clean",
            &json!({"content": "```text\ncompressed\n```"}),
        )
        .unwrap();
        assert_eq!(cleaned, "compressed");
    }
}
