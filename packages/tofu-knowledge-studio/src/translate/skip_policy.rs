//! Conservative identity policy for automatic translation
//! (`lib/translate/skip_policy.py`).

use crate::error::StudioResult;
use crate::translate::text_ratios::{
    cjk_ratio, is_predominantly_chinese, is_predominantly_english, is_py_whitespace, py_strip,
};
use crate::util::{opt_str, req_str};
use regex::Regex;
use serde_json::{json, Value};
use std::sync::OnceLock;

fn url_or_path_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\A(?:[A-Za-z][A-Za-z0-9+.\-]*://|/|~/|\.{1,2}/|[A-Za-z]:[\\/])\S*\z")
            .expect("valid regex")
    })
}

/// Exact equivalent of Python `re.compile(r"[^\W\d_]", re.UNICODE)`.
fn has_letter_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[\p{L}\p{Nl}\p{No}]").expect("valid regex"))
}

fn code_fence_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?s)```.*?```|~~~.*?~~~").expect("valid regex"))
}

fn inline_code_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"`[^`\n]+`").expect("valid regex"))
}

fn url_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)https?://\S+|www\.\S+").expect("valid regex"))
}

fn html_tag_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"</?[A-Za-z][A-Za-z0-9:_-]*[^>]*>").expect("valid regex"))
}

fn dotted_ident_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\b[A-Za-z_][A-Za-z0-9_]*\.[A-Za-z_][A-Za-z0-9_.]*\b").expect("valid regex")
    })
}

fn snake_ident_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\b[A-Za-z]+(?:_[A-Za-z0-9]+)+\b").expect("valid regex"))
}

pub fn prose_for_language_identity(text: &str) -> String {
    let s1 = code_fence_re().replace_all(text, " ");
    let s2 = inline_code_re().replace_all(&s1, " ");
    let s3 = url_re().replace_all(&s2, " ");
    let s4 = html_tag_re().replace_all(&s3, " ");
    let s5 = dotted_ident_re().replace_all(&s4, " ");
    snake_ident_re().replace_all(&s5, " ").into_owned()
}

fn is_en_function_word(word_lower: &str) -> bool {
    matches!(
        word_lower,
        "the"
            | "and"
            | "are"
            | "was"
            | "were"
            | "been"
            | "being"
            | "have"
            | "has"
            | "had"
            | "will"
            | "would"
            | "could"
            | "should"
            | "please"
            | "because"
            | "about"
            | "into"
            | "over"
            | "also"
            | "just"
            | "this"
            | "that"
            | "these"
            | "those"
            | "with"
            | "from"
            | "your"
            | "our"
            | "their"
            | "they"
            | "what"
            | "which"
            | "when"
            | "where"
            | "who"
            | "how"
            | "why"
            | "there"
            | "here"
            | "can"
            | "for"
            | "not"
            | "but"
            | "you"
            | "its"
            | "a"
            | "an"
            | "of"
            | "to"
            | "is"
            | "in"
            | "on"
            | "as"
            | "at"
            | "by"
            | "or"
            | "if"
            | "so"
            | "do"
            | "no"
    )
}

/// Linear O(N) exact equivalent of `(?i)(?<![A-Za-z])(?:the|and|...|no)(?![A-Za-z])`.
pub fn has_english_prose(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_alphabetic() {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
                i += 1;
            }
            let len = i - start;
            if len <= 7 {
                let mut buf = [0u8; 7];
                for (dst, &src) in buf[..len].iter_mut().zip(&bytes[start..i]) {
                    *dst = src.to_ascii_lowercase();
                }
                if let Ok(word) = std::str::from_utf8(&buf[..len]) {
                    if is_en_function_word(word) {
                        return true;
                    }
                }
            }
        } else {
            i += 1;
        }
    }
    false
}

pub fn identity_invariant_reason(text: &str, target: &str) -> (bool, &'static str) {
    if text.is_empty() {
        return (false, "");
    }
    if !has_letter_re().is_match(text) {
        return (true, "no translatable letters (symbols/digits only)");
    }
    if !text.chars().any(is_py_whitespace) && url_or_path_re().is_match(text) {
        return (true, "path-or-URL token");
    }

    let normalized_target = target.to_lowercase();
    let target_is_chinese =
        normalized_target.starts_with("chinese") || normalized_target.contains("zh");
    let target_is_english = normalized_target == "en"
        || normalized_target.starts_with("english")
        || normalized_target.starts_with("en-")
        || normalized_target.starts_with("en_");

    if target_is_chinese {
        let prose = prose_for_language_identity(text);
        if is_predominantly_chinese(&prose) && !has_english_prose(&prose) {
            return (true, "source already Chinese (target Chinese)");
        }
    } else if target_is_english && is_predominantly_english(text) && cjk_ratio(text) < 0.05 {
        return (true, "source already English (target English)");
    }
    (false, "")
}

/// Evaluate automatic-translation skip gate before optional statistical
/// `lib.text_lang.detect_language` confirmation.
pub fn skip_policy_check(text: &str, target: &str) -> (&'static str, bool, &'static str) {
    let (invariant, reason) = identity_invariant_reason(py_strip(text), target);
    if !invariant {
        return ("translate", false, "");
    }
    if matches!(
        reason,
        "no translatable letters (symbols/digits only)" | "path-or-URL token"
    ) {
        return ("skip", true, reason);
    }
    ("need_detect", true, reason)
}

pub fn op_identity_invariant_reason(payload: &Value) -> StudioResult<Value> {
    let text = opt_str(payload, "text").unwrap_or("");
    let target = opt_str(payload, "target").unwrap_or("");
    let (invariant, reason) = identity_invariant_reason(text, target);
    Ok(json!({
        "invariant": invariant,
        "reason": reason,
    }))
}

pub fn op_skip_policy_check(payload: &Value) -> StudioResult<Value> {
    let text = req_str(payload, "text")?;
    let target = opt_str(payload, "target").unwrap_or("");
    let (decision, invariant, reason) = skip_policy_check(text, target);
    Ok(json!({
        "decision": decision,
        "invariant": invariant,
        "reason": reason,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_symbols_and_paths() {
        assert_eq!(
            identity_invariant_reason("=== 12345 === 67.89 ===", "Chinese"),
            (true, "no translatable letters (symbols/digits only)")
        );
        assert_eq!(
            identity_invariant_reason("/mnt/data/chatui/server.py", "Chinese"),
            (true, "path-or-URL token")
        );
        assert_eq!(
            identity_invariant_reason("C:\\Users\\me\\notes.txt", "Chinese"),
            (true, "path-or-URL token")
        );
        assert_eq!(
            identity_invariant_reason("The config lives at /etc/tofu/config.json.", "Chinese"),
            (false, "")
        );
    }

    #[test]
    fn test_identifier_heavy_chinese_and_mixed() {
        let zh = "这时你只能看到最终 `content`，来源：https://docs.x.ai/guide，以及 `reasoning_content` 和 SDK。";
        assert_eq!(
            identity_invariant_reason(zh, "Chinese"),
            (true, "source already Chinese (target Chinese)")
        );
        let mixed = "以上改动已经合入主分支。Please check the logs for details.";
        assert_eq!(identity_invariant_reason(mixed, "Chinese"), (false, ""));
    }
}
