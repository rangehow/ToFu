#![forbid(unsafe_code)]
//! Unified tool & subagent output redaction + UTF-8-safe budgeting pipeline.
//!
//! Guarantees two invariants across every tool, verification hook, and subagent
//! summary boundary:
//! 1. Secrets are redacted BEFORE truncation so slicing can never bisect a
//!    token and leak a recognizable prefix.
//! 2. Head/tail or prefix truncation operates on valid UTF-8 scalar boundaries
//!    via `tofu_bytes_util` and never exceeds `max_bytes`.

use tofu_bytes_util::redact::{redact_known_values, redact_text, REDACTED_ANGLE};
use tofu_bytes_util::{
    truncate_chars_with_flag, truncate_utf8_prefix_str, truncate_utf8_tail_str,
};

/// Result of bounding a text payload under a byte budget.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundedText {
    pub text: String,
    pub original_bytes: usize,
    pub truncated: bool,
}

/// Bound `raw` to at most `max_bytes` UTF-8 bytes, preserving `head_ratio_pct`%
/// from the start and the remainder from the end with a compact omission marker.
///
/// Always produces valid UTF-8 with `result.text.len() <= max_bytes`.
pub fn bound_head_tail_utf8(raw: &str, max_bytes: usize, head_ratio_pct: u8) -> BoundedText {
    let original_bytes = raw.len();
    if original_bytes <= max_bytes {
        return BoundedText {
            text: raw.to_owned(),
            original_bytes,
            truncated: false,
        };
    }
    if max_bytes == 0 {
        return BoundedText {
            text: String::new(),
            original_bytes,
            truncated: true,
        };
    }
    let ratio = head_ratio_pct.min(100) as usize;
    let marker = format!("\n... [output truncated: original {original_bytes} bytes] ...\n");
    if max_bytes <= marker.len() {
        return BoundedText {
            text: truncate_utf8_prefix_str(raw, max_bytes).to_owned(),
            original_bytes,
            truncated: true,
        };
    }
    let content_budget = max_bytes - marker.len();
    let head_budget = (content_budget.saturating_mul(ratio)) / 100;
    let tail_budget = content_budget.saturating_sub(head_budget);
    let head = truncate_utf8_prefix_str(raw, head_budget);
    let tail = truncate_utf8_tail_str(raw, tail_budget);
    let mut out = String::with_capacity(head.len() + marker.len() + tail.len());
    out.push_str(head);
    out.push_str(&marker);
    out.push_str(tail);
    BoundedText {
        text: out,
        original_bytes,
        truncated: true,
    }
}

/// Redact standard secret patterns and `extra_secrets` FIRST, then bound to
/// `max_bytes` UTF-8 bytes preserving head + tail context.
pub fn bound_and_redact(
    raw: &str,
    max_bytes: usize,
    head_ratio_pct: u8,
    extra_secrets: &[&str],
) -> BoundedText {
    let redacted = redact_text(raw);
    let redacted = if extra_secrets.is_empty() {
        redacted
    } else {
        redact_known_values(&redacted, extra_secrets, REDACTED_ANGLE)
    };
    bound_head_tail_utf8(&redacted, max_bytes, head_ratio_pct)
}

/// Trim, redact standard secret patterns, and bound a summary to `max_chars`
/// Unicode scalar values.
pub fn bound_summary_chars(raw: &str, max_chars: usize) -> String {
    let redacted = redact_text(raw.trim());
    truncate_chars_with_flag(&redacted, max_chars).0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bound_head_tail_utf8_respects_budget_and_multibyte_boundaries() {
        let raw = "开始🚀".repeat(80);
        let bounded = bound_head_tail_utf8(&raw, 160, 50);
        assert!(bounded.truncated);
        assert_eq!(bounded.original_bytes, raw.len());
        assert!(bounded.text.len() <= 160);
        assert!(bounded.text.contains("[output truncated:"));
        assert!(bounded.text.starts_with("开始"));
        assert!(bounded.text.ends_with("🚀"));
    }

    #[test]
    fn bound_and_redact_strips_secrets_before_truncation() {
        let secret = "sk-proj-supersecretvalue1234567890abcdef";
        let payload = format!("header Authorization: Bearer {secret} {}", "x".repeat(500));
        let bounded = bound_and_redact(&payload, 120, 60, &[]);
        assert!(bounded.truncated);
        assert!(!bounded.text.contains("supersecretvalue"));
        assert!(bounded.text.contains("<redacted>"));
        assert!(bounded.text.len() <= 120);
    }

    #[test]
    fn bound_summary_chars_trims_redacts_and_caps() {
        let summary = bound_summary_chars(
            "  done with token=secret_abc123456789 and extra tail  ",
            32,
        );
        assert!(!summary.contains("secret_abc123456789"));
        assert!(summary.chars().count() <= 32);
    }
}
