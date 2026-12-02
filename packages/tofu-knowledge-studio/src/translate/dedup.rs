//! Repetition-loop detection and truncation for translation outputs
//! (`lib/translate/dedup.py`).
//!
//! Uses Unicode scalar (`Vec<char>`) indexing and `IndexMap` first-seen
//! tie-breaking to match Python `Counter.most_common(1)` and `str` slicing
//! identically.

use crate::error::StudioResult;
use crate::translate::text_ratios::{py_rstrip, py_strip};
use crate::util::{char_prefix, req_str};
use indexmap::IndexMap;
use serde_json::{json, Value};

const INLINE_CANDIDATE_UNITS: &[usize] = &[50, 100, 150, 200, 250, 300, 400, 500];
const CONSEC_THRESHOLD: usize = 6;
const BLOCK_MIN_REPEATS: usize = 4;

pub fn dedup_inline_loop(
    line: &str,
    max_repeats: usize,
    min_unit: usize,
    max_unit: usize,
    sample_step: usize,
) -> (String, bool, Vec<String>) {
    let chars: Vec<char> = line.chars().collect();
    let length = chars.len();
    if length < min_unit.saturating_mul(max_repeats + 1) {
        return (line.to_string(), false, Vec::new());
    }
    let step = sample_step.max(1);

    for &unit_len in INLINE_CANDIDATE_UNITS {
        if unit_len > max_unit || unit_len.saturating_mul(max_repeats + 1) > length {
            continue;
        }
        let mut window_counts: IndexMap<&[char], usize> = IndexMap::new();
        let limit = length - unit_len;
        let mut i = 0;
        while i < limit {
            let win = &chars[i..i + unit_len];
            *window_counts.entry(win).or_insert(0) += 1;
            i += step;
        }

        // First-seen tie-breaking matches Python Counter.most_common(1).
        let mut best_window: Option<&[char]> = None;
        let mut best_count: usize = 0;
        for (win, count) in window_counts {
            if count > best_count {
                best_count = count;
                best_window = Some(win);
            }
        }
        let Some(best_win) = best_window else {
            continue;
        };
        if best_count < max_repeats + 1 {
            continue;
        }

        let Some(first_pos) = chars.windows(unit_len).position(|w| w == best_win) else {
            continue;
        };
        let Some(rel_second) = chars[first_pos + 1..]
            .windows(unit_len)
            .position(|w| w == best_win)
        else {
            continue;
        };
        let second_pos = first_pos + 1 + rel_second;
        let actual_unit_len = second_pos - first_pos;
        if actual_unit_len < min_unit || actual_unit_len > max_unit.saturating_mul(2) {
            continue;
        }

        let unit = &chars[first_pos..first_pos + actual_unit_len];
        let mut count: usize = 0;
        let mut pos = first_pos;
        while pos + actual_unit_len <= length && &chars[pos..pos + actual_unit_len] == unit {
            count += 1;
            pos += actual_unit_len;
        }
        if count <= max_repeats {
            continue;
        }

        let keep_end = first_pos + actual_unit_len * max_repeats;
        let loop_end = first_pos + actual_unit_len * count;
        let cleaned_len = keep_end + (length - loop_end);
        let mut cleaned = String::with_capacity(line.len());
        for &ch in &chars[..keep_end] {
            cleaned.push(ch);
        }
        for &ch in &chars[loop_end..] {
            cleaned.push(ch);
        }
        let unit_preview: String = unit.iter().take(80).collect();
        let warn = format!(
            "[Translate] Inline repetition: {actual_unit_len}-char block repeated {count}x \
             (keeping {max_repeats}), line {length}→{cleaned_len} chars. Block: {unit_preview}"
        );
        return (cleaned, true, vec![warn]);
    }

    (line.to_string(), false, Vec::new())
}

pub fn dedup_repetition_loop(text: &str, max_repeats: usize) -> (String, bool, Vec<String>) {
    let mut truncated = false;
    let mut warnings: Vec<String> = Vec::new();

    // Phase 1: Inline (no-newline) substring repetition.
    let mut out_lines: Vec<String> = Vec::new();
    for line in text.split('\n') {
        if line.chars().count() > 800 {
            let (cleaned_line, was_cut, mut line_warns) =
                dedup_inline_loop(line, max_repeats, 50, 600, 10);
            warnings.append(&mut line_warns);
            if was_cut {
                truncated = true;
                out_lines.push(cleaned_line);
                continue;
            }
        }
        out_lines.push(line.to_string());
    }
    let mut current = out_lines.join("\n");

    // Phase 2: Single-line consecutive repetition.
    let mut lines: Vec<String> = current.split('\n').map(ToString::to_string).collect();
    if lines.len() >= CONSEC_THRESHOLD {
        let mut kept: Vec<String> = Vec::with_capacity(lines.len());
        let mut i = 0;
        while i < lines.len() {
            let stripped = py_strip(&lines[i]);
            if stripped.chars().count() >= 15 {
                let mut run_len = 1;
                while i + run_len < lines.len() && py_strip(&lines[i + run_len]) == stripped {
                    run_len += 1;
                }
                if run_len >= CONSEC_THRESHOLD {
                    for _ in 0..max_repeats.min(run_len) {
                        kept.push(lines[i].clone());
                    }
                    warnings.push(format!(
                        "[Translate] Single-line repetition: \"{}\" repeated {}x in a row (keeping {})",
                        char_prefix(stripped, 80),
                        run_len,
                        max_repeats
                    ));
                    i += run_len;
                    truncated = true;
                    continue;
                }
            }
            kept.push(lines[i].clone());
            i += 1;
        }
        // Preserve exact Python quirk: rstrip whenever `truncated` is true
        // (including if Phase 1 set it and lines.len() >= 6).
        if truncated {
            let joined = kept.join("\n");
            current = py_rstrip(&joined).to_string();
            lines = current.split('\n').map(ToString::to_string).collect();
        }
    }

    // Phase 3: Multi-line block consecutive repetition (block sizes 2..=8).
    for block_size in 2..=8 {
        if lines.len() < block_size * BLOCK_MIN_REPEATS {
            continue;
        }
        let mut i = 0;
        let mut found_loop = false;
        let mut new_lines: Vec<String> = Vec::with_capacity(lines.len());
        while i < lines.len() {
            if i + block_size * BLOCK_MIN_REPEATS <= lines.len() {
                let block = &lines[i..i + block_size];
                let block_chars: usize = block.iter().map(|l| py_strip(l).chars().count()).sum();
                if block_chars >= 30 {
                    let mut repeats = 1;
                    let mut pos = i + block_size;
                    while pos + block_size <= lines.len() {
                        if &lines[pos..pos + block_size] == block {
                            repeats += 1;
                            pos += block_size;
                        } else {
                            break;
                        }
                    }
                    if repeats >= BLOCK_MIN_REPEATS {
                        for r in 0..max_repeats.min(repeats) {
                            let start = i + r * block_size;
                            new_lines.extend_from_slice(&lines[start..start + block_size]);
                        }
                        let block_preview = block
                            .iter()
                            .take(3)
                            .map(|l| char_prefix(py_strip(l), 40))
                            .collect::<Vec<_>>()
                            .join(" | ");
                        warnings.push(format!(
                            "[Translate] Block repetition: {block_size}-line block repeated {repeats}x \
                             (keeping {max_repeats}). Block: {}",
                            char_prefix(&block_preview, 120)
                        ));
                        i += block_size * repeats;
                        found_loop = true;
                        truncated = true;
                        continue;
                    }
                }
            }
            new_lines.push(lines[i].clone());
            i += 1;
        }
        if found_loop {
            let joined = new_lines.join("\n");
            current = py_rstrip(&joined).to_string();
            break;
        }
    }

    (current, truncated, warnings)
}

pub fn op_dedup_repetition_loop(payload: &Value) -> StudioResult<Value> {
    let text = req_str(payload, "text")?;
    let max_repeats = payload
        .get("max_repeats")
        .and_then(Value::as_u64)
        .unwrap_or(3) as usize;
    let (cleaned, truncated, warnings) = dedup_repetition_loop(text, max_repeats);
    Ok(json!({
        "text": cleaned,
        "truncated": truncated,
        "warnings": warnings,
    }))
}

pub fn op_dedup_inline_loop(payload: &Value) -> StudioResult<Value> {
    let line = req_str(payload, "line")?;
    let max_repeats = payload
        .get("max_repeats")
        .and_then(Value::as_u64)
        .unwrap_or(3) as usize;
    let min_unit = payload
        .get("min_unit")
        .and_then(Value::as_u64)
        .unwrap_or(50) as usize;
    let max_unit = payload
        .get("max_unit")
        .and_then(Value::as_u64)
        .unwrap_or(600) as usize;
    let sample_step = payload
        .get("sample_step")
        .and_then(Value::as_u64)
        .unwrap_or(10) as usize;
    let (cleaned, truncated, warnings) =
        dedup_inline_loop(line, max_repeats, min_unit, max_unit, sample_step);
    Ok(json!({
        "text": cleaned,
        "truncated": truncated,
        "warnings": warnings,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_inline_loop_unicode() {
        let unit = "这是一段专门用于测试内联重复循环截断逻辑的中文长句子，确保单次重复单元的字符数量严格超过六十个字符以便稳定触发窗口采样。";
        let line = format!("前缀：{}后缀", unit.repeat(20));
        let (cleaned, cut, warns) = dedup_repetition_loop(&line, 3);
        assert!(cut);
        assert!(cleaned.starts_with("前缀："));
        assert!(cleaned.ends_with("后缀"));
        assert!(
            cleaned.chars().count()
                <= "前缀：".chars().count() + unit.chars().count() * 4 + "后缀".chars().count()
        );
        assert_eq!(warns.len(), 1);
    }

    #[test]
    fn test_single_line_and_block_repetition() {
        let single = ["这是一行重复超过六次的文本内容。"; 8].join("\n");
        let (cleaned, cut, warns) = dedup_repetition_loop(&single, 2);
        assert!(cut);
        assert_eq!(cleaned.lines().count(), 2);
        assert_eq!(warns.len(), 1);

        let mut block_lines = Vec::new();
        for _ in 0..5 {
            block_lines.push("第一行内容足够长用于测试块重复");
            block_lines.push("第二行内容同样足够长用于测试块重复");
        }
        let (cleaned_b, cut_b, warns_b) = dedup_repetition_loop(&block_lines.join("\n"), 2);
        assert!(cut_b);
        assert_eq!(cleaned_b.lines().count(), 4);
        assert_eq!(warns_b.len(), 1);
    }
}
