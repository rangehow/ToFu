//! `<notranslate>` / `<nt>` / protocol-tag / `<think>` block extraction and
//! placeholder re-attachment (`lib/translate/notranslate.py`).

use crate::error::StudioResult;
use crate::translate::text_ratios::{py_list_str_repr, py_rstrip, py_strip};
use crate::util::req_str;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::OnceLock;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotranslateBlock {
    pub placeholder: String,
    pub content: String,
    #[serde(default = "default_kind")]
    pub kind: String,
}

fn default_kind() -> String {
    "notranslate".to_string()
}

fn notranslate_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?is)<notranslate>(.*?)</notranslate>").expect("valid regex"))
}

fn notranslate_alias_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?is)<nt>(.*?)</nt>").expect("valid regex"))
}

fn protocol_tag_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)</?proposed_plan>").expect("valid regex"))
}

fn protocol_tag_full_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\A</?proposed_plan>\z").expect("valid regex"))
}

fn think_tag_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)</?think>").expect("valid regex"))
}

pub fn nt_placeholder_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"⟦NT_(\d+)⟧").expect("valid regex"))
}

fn nt_placeholder_loose_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)[⟦\[\(\{【〔《「『]\s*N\s*T\s*_\s*[\d０-９]+\s*[⟧\]\)\}】〕》」』]")
            .expect("valid regex")
    })
}

pub fn extract_notranslate_blocks(text: &str) -> (String, Vec<NotranslateBlock>) {
    let mut all_matches: Vec<(usize, usize, String)> = Vec::new();
    for cap in notranslate_re().captures_iter(text) {
        if let (Some(full), Some(inner)) = (cap.get(0), cap.get(1)) {
            all_matches.push((full.start(), full.end(), inner.as_str().to_string()));
        }
    }
    for cap in notranslate_alias_re().captures_iter(text) {
        if let (Some(full), Some(inner)) = (cap.get(0), cap.get(1)) {
            all_matches.push((full.start(), full.end(), inner.as_str().to_string()));
        }
    }
    for m in protocol_tag_re().find_iter(text) {
        all_matches.push((m.start(), m.end(), m.as_str().to_string()));
    }
    for m in think_tag_re().find_iter(text) {
        all_matches.push((m.start(), m.end(), m.as_str().to_string()));
    }

    if all_matches.is_empty() {
        return (text.to_string(), Vec::new());
    }

    // Stable sort by match start offset (matches Python `all_matches.sort(key=lambda x: x[0])`).
    all_matches.sort_by_key(|item| item.0);

    let mut blocks: Vec<NotranslateBlock> = Vec::new();
    let mut out = String::with_capacity(text.len());
    let mut cursor: usize = 0;

    for (start, end, content) in all_matches {
        if start < cursor {
            continue;
        }
        out.push_str(&text[cursor..start]);
        let ph = format!("⟦NT_{}⟧", blocks.len());
        let kind = if protocol_tag_full_re().is_match(&content) {
            "protocol_tag".to_string()
        } else {
            "notranslate".to_string()
        };
        blocks.push(NotranslateBlock {
            placeholder: ph.clone(),
            content,
            kind,
        });
        out.push_str(&ph);
        cursor = end;
    }
    out.push_str(&text[cursor..]);
    (py_strip(&out).to_string(), blocks)
}

pub fn has_translatable_text(text: &str) -> bool {
    if text.is_empty() {
        return false;
    }
    let step1 = nt_placeholder_re().replace_all(text, "");
    let step2 = nt_placeholder_loose_re().replace_all(&step1, "");
    !py_strip(&step2).is_empty()
}

pub fn reattach_notranslate_blocks_partial(
    translated: &str,
    blocks: &[NotranslateBlock],
) -> String {
    if blocks.is_empty() {
        return translated.to_string();
    }
    let mut out = translated.to_string();
    for block in blocks {
        if out.contains(&block.placeholder) {
            out = out.replacen(&block.placeholder, &block.content, 1);
        }
    }
    out
}

pub fn reattach_notranslate_blocks(
    translated: &str,
    blocks: &[NotranslateBlock],
) -> (String, Vec<String>) {
    if blocks.is_empty() {
        return (translated.to_string(), Vec::new());
    }
    let mut out = translated.to_string();
    let mut missing: Vec<String> = Vec::new();
    let mut missing_protocol_tag = false;
    let mut warnings: Vec<String> = Vec::new();

    for b in blocks {
        if out.contains(&b.placeholder) {
            out = out.replacen(&b.placeholder, &b.content, 1);
        } else if b.kind == "protocol_tag" {
            missing_protocol_tag = true;
        } else {
            missing.push(b.content.clone());
        }
    }

    if missing_protocol_tag {
        warnings.push(
            "[Translate] proposed-plan delimiter dropped by LLM; discarding the incomplete translated envelope"
                .to_string(),
        );
        out = protocol_tag_re().replace_all(&out, "").into_owned();
    }

    if nt_placeholder_re().is_match(&out) || nt_placeholder_loose_re().is_match(&out) {
        let mut leftover: Vec<String> = nt_placeholder_re()
            .captures_iter(&out)
            .filter_map(|c| c.get(1).map(|m| m.as_str().to_string()))
            .collect();
        for m in nt_placeholder_loose_re().find_iter(&out) {
            leftover.push(m.as_str().to_string());
        }
        let preview_slice = &leftover[..leftover.len().min(5)];
        warnings.push(format!(
            "[Translate] notranslate placeholders survived into output, stripping: {}",
            py_list_str_repr(preview_slice)
        ));
        out = nt_placeholder_loose_re().replace_all(&out, "").into_owned();
        out = nt_placeholder_re().replace_all(&out, "").into_owned();
    }

    if !missing.is_empty() {
        warnings.push(format!(
            "[Translate] {} notranslate block(s) dropped by LLM, appending at end as fallback",
            missing.len()
        ));
        let trimmed = py_rstrip(&out);
        out = format!("{trimmed}\n{}", missing.join("\n"));
    }

    (out, warnings)
}

pub fn parse_blocks_value(v: Option<&Value>) -> Vec<NotranslateBlock> {
    let Some(arr) = v.and_then(Value::as_array) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|item| {
            let obj = item.as_object()?;
            let placeholder = obj.get("placeholder")?.as_str()?.to_string();
            let content = obj.get("content")?.as_str()?.to_string();
            let kind = obj
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("notranslate")
                .to_string();
            Some(NotranslateBlock {
                placeholder,
                content,
                kind,
            })
        })
        .collect()
}

pub fn op_extract_notranslate_blocks(payload: &Value) -> StudioResult<Value> {
    let text = req_str(payload, "text")?;
    let (cleaned, blocks) = extract_notranslate_blocks(text);
    Ok(json!({
        "text": cleaned,
        "blocks": blocks,
    }))
}

pub fn op_has_translatable_text(payload: &Value) -> StudioResult<Value> {
    let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
    Ok(json!(has_translatable_text(text)))
}

pub fn op_reattach_notranslate_blocks_partial(payload: &Value) -> StudioResult<Value> {
    let translated = payload
        .get("translated")
        .and_then(Value::as_str)
        .unwrap_or("");
    let blocks = parse_blocks_value(payload.get("blocks"));
    Ok(json!(reattach_notranslate_blocks_partial(
        translated, &blocks
    )))
}

pub fn op_reattach_notranslate_blocks(payload: &Value) -> StudioResult<Value> {
    let translated = payload
        .get("translated")
        .and_then(Value::as_str)
        .unwrap_or("");
    let blocks = parse_blocks_value(payload.get("blocks"));
    let (text, warnings) = reattach_notranslate_blocks(translated, &blocks);
    Ok(json!({
        "text": text,
        "warnings": warnings,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_and_reattach_roundtrip() {
        let src = "Hello <notranslate>foo()</notranslate> and `<think>` plus <proposed_plan>body</proposed_plan>";
        let (cleaned, blocks) = extract_notranslate_blocks(src);
        assert_eq!(blocks.len(), 4);
        assert_eq!(blocks[0].content, "foo()");
        assert_eq!(blocks[0].kind, "notranslate");
        assert_eq!(blocks[1].content, "<think>");
        assert_eq!(blocks[1].kind, "notranslate");
        assert_eq!(blocks[2].content, "<proposed_plan>");
        assert_eq!(blocks[2].kind, "protocol_tag");
        assert_eq!(blocks[3].content, "</proposed_plan>");
        assert_eq!(blocks[3].kind, "protocol_tag");

        let (restored, warnings) = reattach_notranslate_blocks(&cleaned, &blocks);
        assert_eq!(
            restored,
            "Hello foo() and `<think>` plus <proposed_plan>body</proposed_plan>"
        );
        assert!(warnings.is_empty());
    }

    #[test]
    fn test_missing_protocol_tag_discards_envelope() {
        let src = "<proposed_plan>Hello</proposed_plan>";
        let (_cleaned, blocks) = extract_notranslate_blocks(src);
        let (out, warnings) = reattach_notranslate_blocks("⟦NT_0⟧你好", &blocks);
        assert_eq!(out, "你好");
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("proposed-plan delimiter dropped"));
    }

    #[test]
    fn test_has_translatable_and_loose_strip() {
        assert!(!has_translatable_text("  ⟦NT_0⟧ 【NT_1】 "));
        assert!(has_translatable_text("⟦NT_0⟧ hello"));
        let blocks = vec![NotranslateBlock {
            placeholder: "⟦NT_0⟧".into(),
            content: "CODE".into(),
            kind: "notranslate".into(),
        }];
        let (out, warnings) = reattach_notranslate_blocks("译文 【NT_0】", &blocks);
        assert_eq!(out, "译文\nCODE");
        assert_eq!(warnings.len(), 2);
    }
}
