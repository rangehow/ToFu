//! Pure translation content checks and leading-reasoning cleanup
//! (`lib/translate/engine/_quality_checks.py`).

use crate::error::StudioResult;
use crate::translate::engine_split::{ends_in_open_link, ends_midsentence};
use crate::translate::notranslate::nt_placeholder_re;
use crate::translate::text_ratios::{
    cjk_ratio, is_predominantly_chinese, is_predominantly_english, py_rstrip, py_str_repr,
};
use crate::util::{char_suffix, opt_str, py_fmt_fixed};
use indexmap::IndexSet;
use regex::Regex;
use serde_json::{json, Value};
use std::sync::OnceLock;
use unicode_normalization::UnicodeNormalization;

fn think_open_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)<think>").expect("valid regex"))
}

fn leading_think_block_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?is)\A\s*<think>.*?</think>\s*").expect("valid regex"))
}

fn leading_unclosed_think_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\A\s*<think>").expect("valid regex"))
}

fn ascii_word_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[A-Za-z0-9_]+").expect("valid regex"))
}

fn interleaved_letters_digits_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"[A-Za-z][0-9]+[A-Za-z]|[0-9][A-Za-z]+[0-9]").expect("valid regex")
    })
}

fn dimension_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A[0-9]+(?:[xX][0-9]+)+\z").expect("valid regex"))
}

pub fn markdown_escape_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\([_.#:/-])").expect("valid regex"))
}

pub fn strip_model_thinking(text: &str) -> String {
    if text.is_empty() || !think_open_re().is_match(text) {
        return text.to_string();
    }
    let mut out = text;
    while let Some(m) = leading_think_block_re().find(out) {
        out = &out[m.end()..];
    }
    if leading_unclosed_think_re().is_match(out) {
        return String::new();
    }
    out.to_string()
}

pub fn targets_chinese(target: &str) -> bool {
    let lower = target.to_lowercase();
    lower.starts_with("chinese") || lower.contains("zh")
}

pub fn translation_truncation_verdict(
    text: &str,
    clen: usize,
    finish: &str,
    target_is_chinese: bool,
    model: &str,
    source_text: &str,
) -> (bool, String) {
    let tlen = text.chars().count();
    let short_floor = if target_is_chinese { 0.30 } else { 0.20 };
    let soft_trunc_floor = if target_is_chinese { 0.45 } else { 0.35 };

    if finish == "length" {
        return (true, format!("finish_reason=length, model={model}"));
    }
    if ends_in_open_link(text) && !ends_in_open_link(source_text) {
        let tail = char_suffix(py_rstrip(text), 16);
        let tail_repr = py_str_repr(tail);
        return (
            true,
            format!("ends inside an unclosed Markdown link (tail={tail_repr}), model={model}"),
        );
    }
    if clen > 500 && (tlen as f64) < (clen as f64) * short_floor {
        let pct = py_fmt_fixed((tlen as f64) / (clen as f64) * 100.0, 0);
        let floor_pct = py_fmt_fixed(short_floor * 100.0, 0);
        return (
            true,
            format!("output too short ({tlen}/{clen} = {pct}%, floor={floor_pct}%), model={model}"),
        );
    }
    if clen > 200 && (tlen as f64) < (clen as f64) * soft_trunc_floor && ends_midsentence(text) {
        let pct = py_fmt_fixed((tlen as f64) / (clen as f64) * 100.0, 0);
        let soft_pct = py_fmt_fixed(soft_trunc_floor * 100.0, 0);
        let tail = char_suffix(py_rstrip(text), 16);
        let tail_repr = py_str_repr(tail);
        return (
            true,
            format!(
                "ends mid-sentence + short ({tlen}/{clen} = {pct}%, soft floor={soft_pct}%, tail={tail_repr}), model={model}"
            ),
        );
    }
    (false, String::new())
}

pub fn translation_noop_verdict(
    output: &str,
    source_text: &str,
    target: &str,
    model: &str,
) -> (bool, String) {
    let target_is_chinese = targets_chinese(target);
    let src_already_target = target_is_chinese && is_predominantly_chinese(source_text);
    let out_len = output.chars().count();
    let src_len = source_text.chars().count();

    if !src_already_target && output == source_text && src_len >= 40 {
        return (
            true,
            format!("output==input verbatim ({out_len} chars), model={model}"),
        );
    }
    if target_is_chinese && out_len >= 200 && cjk_ratio(source_text) < 0.1 {
        let out_cjk = cjk_ratio(output);
        if out_cjk < 0.05 {
            let pct = py_fmt_fixed(out_cjk * 100.0, 2);
            return (
                true,
                format!(
                    "output cjk_ratio={pct}% for target=Chinese (len={out_len}), model={model}"
                ),
            );
        }
    }
    (false, String::new())
}

pub fn translation_flip_verdict(
    output: &str,
    source_text: &str,
    target_is_chinese: bool,
    model: &str,
) -> (bool, String) {
    let src_cjk = cjk_ratio(source_text);
    let out_cjk = cjk_ratio(output);
    let out_len = output.chars().count();

    if target_is_chinese
        && out_len >= 200
        && src_cjk >= 0.10
        && is_predominantly_english(output)
        && out_cjk < src_cjk
    {
        return (
            true,
            format!(
                "wrong-language flip: target=Chinese, source cjk_ratio={} but output latin-dominant (out cjk={}, len={out_len}), model={model}",
                py_fmt_fixed(src_cjk, 2),
                py_fmt_fixed(out_cjk, 2)
            ),
        );
    }
    (false, String::new())
}

pub fn overgeneration_verdict(
    output: &str,
    clen: usize,
    model: &str,
    ratio: f64,
    absolute: f64,
    minimum_input: usize,
) -> (bool, String) {
    let out_len = output.chars().count();
    if clen >= minimum_input
        && (out_len as f64) > (clen as f64) * ratio
        && (out_len as f64) - (clen as f64) > absolute
    {
        let mult = py_fmt_fixed((out_len as f64) / (clen as f64), 1);
        let ratio_str = py_fmt_fixed(ratio, 0);
        let abs_str = if absolute.fract() == 0.0 && absolute.abs() < (i64::MAX as f64) {
            format!("{}", absolute as i64)
        } else {
            format!("{absolute}")
        };
        return (
            true,
            format!(
                "over-generated: output {out_len}/{clen} = {mult}x input (ratio floor={ratio_str}x, abs floor={abs_str}), model={model}"
            ),
        );
    }
    (false, String::new())
}

#[inline]
fn is_scheme_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'+' | b'.' | b'-')
}

#[inline]
fn is_url_tail_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'/' | b':' | b'#' | b'-')
}

/// Linear O(N) scanner matching Python
/// `r'(?<![A-Za-z0-9+.-])[A-Za-z][A-Za-z0-9+.-]*://[A-Za-z0-9_./:#-]*[A-Za-z0-9]'`.
fn scan_url_spans(text: &str) -> Vec<(usize, usize)> {
    let bytes = text.as_bytes();
    let mut spans = Vec::new();
    let mut scan_pos: usize = 0;
    let mut min_start: usize = 0;

    while let Some(rel) = text[scan_pos..].find("://") {
        let sep = scan_pos + rel;
        let mut scheme_start = sep;
        while scheme_start > min_start && is_scheme_char(bytes[scheme_start - 1]) {
            scheme_start -= 1;
        }
        let prev_blocks = scheme_start > 0 && is_scheme_char(bytes[scheme_start - 1]);
        if !prev_blocks && scheme_start < sep && bytes[scheme_start].is_ascii_alphabetic() {
            let mut tail_end = sep + 3;
            while tail_end < bytes.len() && is_url_tail_char(bytes[tail_end]) {
                tail_end += 1;
            }
            while tail_end > sep + 3 && !bytes[tail_end - 1].is_ascii_alphanumeric() {
                tail_end -= 1;
            }
            if tail_end > sep + 3 {
                spans.push((scheme_start, tail_end));
                min_start = tail_end;
                scan_pos = tail_end;
                continue;
            }
        }
        scan_pos = sep + 3;
    }
    spans
}

pub fn source_identifiers(source_text: &str) -> Vec<String> {
    let no_nt = nt_placeholder_re().replace_all(source_text, " ");
    let text = markdown_escape_re().replace_all(&no_nt, "$1");

    let url_spans = scan_url_spans(&text);
    let mut identifiers: IndexSet<String> = IndexSet::new();
    for &(start, end) in &url_spans {
        identifiers.insert(text[start..end].to_string());
    }

    let masked = if url_spans.is_empty() {
        text.into_owned()
    } else {
        let mut buf = String::with_capacity(text.len());
        let mut cursor = 0;
        for (start, end) in url_spans {
            buf.push_str(&text[cursor..start]);
            buf.push(' ');
            cursor = end;
        }
        buf.push_str(&text[cursor..]);
        buf
    };

    for m in ascii_word_re().find_iter(&masked) {
        let word = m.as_str().trim_matches('_');
        if word.contains('_')
            || (interleaved_letters_digits_re().is_match(word) && !dimension_re().is_match(word))
        {
            identifiers.insert(word.to_string());
        }
    }

    identifiers.into_iter().collect()
}

pub fn translation_identifier_verdict(
    output: &str,
    source_text: &str,
    model: &str,
) -> (bool, String) {
    let identifiers = source_identifiers(source_text);
    if identifiers.is_empty() {
        return (false, String::new());
    }
    let nfkc: String = output.nfkc().collect();
    let kept_text = markdown_escape_re().replace_all(&nfkc, "$1").to_lowercase();
    let missing: Vec<String> = identifiers
        .into_iter()
        .filter(|token| !kept_text.contains(&token.to_lowercase()))
        .collect();
    if missing.is_empty() {
        return (false, String::new());
    }
    (
        true,
        format!(
            "dropped source identifier(s) {}, model={model}",
            missing.join(", ")
        ),
    )
}

#[derive(Debug, Clone)]
pub enum OvergenSpec {
    Params {
        ratio: f64,
        absolute: f64,
        minimum_input: usize,
    },
    Precomputed(bool, String),
    Skip,
}

#[allow(clippy::too_many_arguments)]
pub fn translation_candidate_verdict(
    text: &str,
    source_text: &str,
    clen: usize,
    target: &str,
    target_is_chinese: bool,
    finish: &str,
    model: &str,
    overgen: OvergenSpec,
) -> (&'static str, String) {
    let (rejected, reason) =
        translation_truncation_verdict(text, clen, finish, target_is_chinese, model, source_text);
    if rejected {
        return ("truncated", reason);
    }
    let (rejected, reason) = translation_noop_verdict(text, source_text, target, model);
    if rejected {
        return ("noop", reason);
    }
    let (rejected, reason) = translation_flip_verdict(text, source_text, target_is_chinese, model);
    if rejected {
        return ("wrong_language", reason);
    }
    match overgen {
        OvergenSpec::Params {
            ratio,
            absolute,
            minimum_input,
        } => {
            let (rejected, reason) =
                overgeneration_verdict(text, clen, model, ratio, absolute, minimum_input);
            if rejected {
                return ("over_generated", reason);
            }
        }
        OvergenSpec::Precomputed(rejected, reason) => {
            if rejected {
                return ("over_generated", reason);
            }
        }
        OvergenSpec::Skip => {
            return ("ok", String::new());
        }
    }
    let (rejected, reason) = translation_identifier_verdict(text, source_text, model);
    if rejected {
        return ("dropped_identifier", reason);
    }
    ("ok", String::new())
}

pub fn op_strip_model_thinking(payload: &Value) -> StudioResult<Value> {
    let text = opt_str(payload, "text").unwrap_or("");
    Ok(json!(strip_model_thinking(text)))
}

pub fn op_targets_chinese(payload: &Value) -> StudioResult<Value> {
    let target = opt_str(payload, "target").unwrap_or("");
    Ok(json!(targets_chinese(target)))
}

pub fn op_truncation_verdict(payload: &Value) -> StudioResult<Value> {
    let text = opt_str(payload, "text").unwrap_or("");
    let clen = payload.get("clen").and_then(Value::as_u64).unwrap_or(0) as usize;
    let finish = opt_str(payload, "finish").unwrap_or("");
    let target_is_chinese = payload
        .get("target_is_chinese")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let model = opt_str(payload, "model").unwrap_or("");
    let source_text = opt_str(payload, "source_text").unwrap_or("");
    let (rejected, reason) =
        translation_truncation_verdict(text, clen, finish, target_is_chinese, model, source_text);
    Ok(json!({"rejected": rejected, "reason": reason}))
}

pub fn op_noop_verdict(payload: &Value) -> StudioResult<Value> {
    let output = opt_str(payload, "output").unwrap_or("");
    let source_text = opt_str(payload, "source_text").unwrap_or("");
    let target = opt_str(payload, "target").unwrap_or("");
    let model = opt_str(payload, "model").unwrap_or("");
    let (rejected, reason) = translation_noop_verdict(output, source_text, target, model);
    Ok(json!({"rejected": rejected, "reason": reason}))
}

pub fn op_flip_verdict(payload: &Value) -> StudioResult<Value> {
    let output = opt_str(payload, "output").unwrap_or("");
    let source_text = opt_str(payload, "source_text").unwrap_or("");
    let target_is_chinese = payload
        .get("target_is_chinese")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let model = opt_str(payload, "model").unwrap_or("");
    let (rejected, reason) =
        translation_flip_verdict(output, source_text, target_is_chinese, model);
    Ok(json!({"rejected": rejected, "reason": reason}))
}

pub fn op_overgeneration_verdict(payload: &Value) -> StudioResult<Value> {
    let output = opt_str(payload, "output").unwrap_or("");
    let clen = payload.get("clen").and_then(Value::as_u64).unwrap_or(0) as usize;
    let model = opt_str(payload, "model").unwrap_or("");
    let ratio = payload.get("ratio").and_then(Value::as_f64).unwrap_or(8.0);
    let absolute = payload
        .get("absolute")
        .and_then(Value::as_f64)
        .unwrap_or(800.0);
    let minimum_input = payload
        .get("minimum_input")
        .and_then(Value::as_u64)
        .unwrap_or(20) as usize;
    let (rejected, reason) =
        overgeneration_verdict(output, clen, model, ratio, absolute, minimum_input);
    Ok(json!({"rejected": rejected, "reason": reason}))
}

pub fn op_source_identifiers(payload: &Value) -> StudioResult<Value> {
    let source_text = opt_str(payload, "source_text").unwrap_or("");
    Ok(json!(source_identifiers(source_text)))
}

pub fn op_identifier_verdict(payload: &Value) -> StudioResult<Value> {
    let output = opt_str(payload, "output").unwrap_or("");
    let source_text = opt_str(payload, "source_text").unwrap_or("");
    let model = opt_str(payload, "model").unwrap_or("");
    let (rejected, reason) = translation_identifier_verdict(output, source_text, model);
    Ok(json!({"rejected": rejected, "reason": reason}))
}

pub fn op_candidate_verdict(payload: &Value) -> StudioResult<Value> {
    let text = opt_str(payload, "text").unwrap_or("");
    let source_text = opt_str(payload, "source_text").unwrap_or("");
    let clen = payload.get("clen").and_then(Value::as_u64).unwrap_or(0) as usize;
    let target = opt_str(payload, "target").unwrap_or("");
    let target_is_chinese = payload
        .get("target_is_chinese")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let finish = opt_str(payload, "finish").unwrap_or("");
    let model = opt_str(payload, "model").unwrap_or("");

    let overgen = if payload
        .get("stop_before_overgen")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        OvergenSpec::Skip
    } else if let Some(arr) = payload.get("overgen_result").and_then(Value::as_array) {
        let rej = arr.first().and_then(Value::as_bool).unwrap_or(false);
        let rsn = arr.get(1).and_then(Value::as_str).unwrap_or("").to_string();
        OvergenSpec::Precomputed(rej, rsn)
    } else {
        let ratio = payload
            .get("overgen_ratio")
            .and_then(Value::as_f64)
            .unwrap_or(8.0);
        let absolute = payload
            .get("overgen_abs")
            .and_then(Value::as_f64)
            .unwrap_or(800.0);
        let minimum_input = payload
            .get("overgen_min_input")
            .and_then(Value::as_u64)
            .unwrap_or(20) as usize;
        OvergenSpec::Params {
            ratio,
            absolute,
            minimum_input,
        }
    };

    let (verdict, reason) = translation_candidate_verdict(
        text,
        source_text,
        clen,
        target,
        target_is_chinese,
        finish,
        model,
        overgen,
    );
    Ok(json!({"verdict": verdict, "reason": reason}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_strip_model_thinking() {
        assert_eq!(
            strip_model_thinking("<think>a</think>\n<think>b</think>\n译文"),
            "译文"
        );
        assert_eq!(strip_model_thinking("<think>unclosed"), "");
        assert_eq!(
            strip_model_thinking("说明 `<think>` 正文"),
            "说明 `<think>` 正文"
        );
    }

    #[test]
    fn test_source_identifiers_and_nfkc() {
        assert_eq!(
            source_identifiers("打开 https://example.com/docs/guide?lang=zh 看看"),
            vec!["https://example.com/docs/guide"]
        );
        assert_eq!(
            source_identifiers("改一下 lib/translate/engine/_quality_checks.py 第42行"),
            vec!["quality_checks"]
        );
        assert_eq!(
            source_identifiers("See Fig.1 for 24x7 on 1920x1080 and 100ms in Q3 and H100"),
            Vec::<String>::new()
        );
        let (dropped, _) = translation_identifier_verdict(
            "H₂O reacts quickly with Fe₃O₄",
            "H2O 和 Fe3O4 的反应很快",
            "m",
        );
        assert!(!dropped);
        let (dropped2, _) = translation_identifier_verdict(
            "为 slides\\_8c32fe7d7c494e45 运行测试。",
            "Run for slides_8c32fe7d7c494e45.",
            "m",
        );
        assert!(!dropped2);
    }

    #[test]
    fn test_url_scanner_linear_on_long_runs() {
        let long = format!("{}://example.com", "a".repeat(50_000));
        let ids = source_identifiers(&long);
        assert_eq!(ids.len(), 1);
    }
}
