//! Shared `ExactDecimal` numeric provenance & anti-number-drop verification for
//! both academic paper figures and slide decks.
//!
//! Catches hallucinated measurements deterministically BEFORE spending Vision
//! Jury calls, and ensures refinement/repair iterations never silently erase
//! grounded numbers from charts, tables, or labels.

#![forbid(unsafe_code)]

use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::{BTreeSet, HashSet};
use std::hash::{Hash, Hasher};

/// Exact canonical decimal value (`1.50 == 1.5`, `17,303 == 17303`).
#[derive(Debug, Clone)]
pub struct ExactDecimal {
    pub display: String,
    neg: bool,
    digits: String,
    exp: i32,
}

impl ExactDecimal {
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim().replace(',', "");
        if trimmed.is_empty() {
            return None;
        }
        let mut s = trimmed.as_str();
        let mut neg = false;
        if let Some(rest) = s.strip_prefix('-') {
            neg = true;
            s = rest;
        } else if let Some(rest) = s.strip_prefix('+') {
            s = rest;
        }
        let (mantissa, exp_part) = if let Some(pos) = s.find(['e', 'E']) {
            let e: i32 = s[pos + 1..].parse().ok()?;
            (&s[..pos], e)
        } else {
            (s, 0)
        };
        if mantissa.is_empty() {
            return None;
        }
        let (int_part, frac_part) = match mantissa.split_once('.') {
            Some((a, b)) => (a, b),
            None => (mantissa, ""),
        };
        if int_part.is_empty() && frac_part.is_empty() {
            return None;
        }
        if !int_part.bytes().all(|b| b.is_ascii_digit())
            || !frac_part.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let raw_exp = exp_part - (frac_part.len() as i32);
        let mut combined = String::with_capacity(int_part.len() + frac_part.len());
        combined.push_str(int_part);
        combined.push_str(frac_part);

        let no_lead = combined.trim_start_matches('0');
        if no_lead.is_empty() {
            return Some(Self {
                display: trimmed,
                neg: false,
                digits: String::new(),
                exp: 0,
            });
        }
        let trimmed_trail = no_lead.trim_end_matches('0');
        let trail_zeros = (no_lead.len() - trimmed_trail.len()) as i32;
        Some(Self {
            display: trimmed,
            neg,
            digits: trimmed_trail.to_owned(),
            exp: raw_exp + trail_zeros,
        })
    }

    pub fn is_zero(&self) -> bool {
        self.digits.is_empty()
    }

    /// Return `self * 10^shift` (used to equate `[0,1]` ratios like `0.782` with `78.2%`).
    pub fn scaled_pow10(&self, shift: i32) -> Self {
        if self.is_zero() {
            return self.clone();
        }
        Self {
            display: self.display.clone(),
            neg: self.neg,
            digits: self.digits.clone(),
            exp: self.exp + shift,
        }
    }

    /// Approximate f64 magnitude for structural-ordinal filtering (e.g. step `1`, `2`, year `2025`).
    pub fn to_f64(&self) -> Option<f64> {
        self.display.parse::<f64>().ok().filter(|v| v.is_finite())
    }
}

impl PartialEq for ExactDecimal {
    fn eq(&self, other: &Self) -> bool {
        self.neg == other.neg && self.digits == other.digits && self.exp == other.exp
    }
}
impl Eq for ExactDecimal {}

impl Hash for ExactDecimal {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.neg.hash(state);
        self.digits.hash(state);
        self.exp.hash(state);
    }
}

impl PartialOrd for ExactDecimal {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ExactDecimal {
    fn cmp(&self, other: &Self) -> Ordering {
        if self == other {
            return Ordering::Equal;
        }
        match (self.is_zero(), other.is_zero()) {
            (true, true) => return Ordering::Equal,
            (true, false) => {
                return if other.neg {
                    Ordering::Greater
                } else {
                    Ordering::Less
                }
            }
            (false, true) => {
                return if self.neg {
                    Ordering::Less
                } else {
                    Ordering::Greater
                }
            }
            (false, false) => {}
        }
        if self.neg != other.neg {
            return if self.neg {
                Ordering::Less
            } else {
                Ordering::Greater
            };
        }
        let mag_a = self.exp + (self.digits.len() as i32);
        let mag_b = other.exp + (other.digits.len() as i32);
        let cmp = match mag_a.cmp(&mag_b) {
            Ordering::Equal => self.digits.cmp(&other.digits),
            ord => ord,
        };
        if self.neg {
            cmp.reverse()
        } else {
            cmp
        }
    }
}

fn is_word_char(ch: char) -> bool {
    ch == '_' || ch.is_alphanumeric()
}

/// Extract measured numeric tokens (percentages like `78.2%` or decimals like `0.782` / `3.14`),
/// ignoring section numbers (`§3.1`), version numbers (`v2.1.3`), and bare structural integers
/// (`Stage 1`, `Panel 2`).
pub fn scan_measured_number_tokens(text: &str) -> Vec<&str> {
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let n = chars.len();
    let mut out = Vec::new();
    let mut idx = 0;
    while idx < n {
        let (byte_start, ch) = chars[idx];
        if ch.is_ascii_digit() {
            let prev = if idx > 0 {
                Some(chars[idx - 1].1)
            } else {
                None
            };
            let blocked_b1 = prev.is_some_and(|p| is_word_char(p) || matches!(p, '.' | '§' | '-'));
            if !blocked_b1 {
                let mut end = idx;
                while end < n && chars[end].1.is_ascii_digit() {
                    end += 1;
                }
                let mut has_dot = false;
                if end + 1 < n && chars[end].1 == '.' && chars[end + 1].1.is_ascii_digit() {
                    has_dot = true;
                    end += 1;
                    while end < n && chars[end].1.is_ascii_digit() {
                        end += 1;
                    }
                }
                let num_byte_end = if end < n { chars[end].0 } else { text.len() };
                let mut pct = end;
                if pct < n && chars[pct].1.is_whitespace() {
                    pct += 1;
                }
                if pct < n && matches!(chars[pct].1, '%' | '％') {
                    out.push(&text[byte_start..num_byte_end]);
                    idx = pct + 1;
                    continue;
                }
                let blocked_b2 =
                    prev.is_some_and(|p| is_word_char(p) || matches!(p, '.' | '§' | ',' | '-'));
                if has_dot && !blocked_b2 {
                    let mut scan = end;
                    let mut lookahead_hits_digit = false;
                    while scan < n && (is_word_char(chars[scan].1) || chars[scan].1 == '.') {
                        if chars[scan].1.is_ascii_digit() {
                            lookahead_hits_digit = true;
                            break;
                        }
                        scan += 1;
                    }
                    if !lookahead_hits_digit {
                        out.push(&text[byte_start..num_byte_end]);
                        idx = end;
                        continue;
                    }
                }
            }
        }
        idx += 1;
    }
    out
}

/// Extract all canonical measured decimals from a text slice.
pub fn measured_numbers_set(text: &str) -> HashSet<ExactDecimal> {
    let mut out = HashSet::new();
    for tok in scan_measured_number_tokens(text) {
        if let Some(d) = ExactDecimal::parse(tok) {
            out.insert(d);
        }
    }
    out
}

/// Also collect all plain numeric literals (including integers and signed decimals) from
/// authoritative source text so percentages/ratios/rounded displays match cleanly.
pub fn all_source_numbers_set(
    source: &str,
    allow_ratio_percent_scale: bool,
) -> HashSet<ExactDecimal> {
    let mut out = measured_numbers_set(source);
    let bytes = source.as_bytes();
    let n = bytes.len();
    let mut i = 0;
    while i < n {
        if bytes[i].is_ascii_digit() {
            let start = i;
            while i < n && (bytes[i].is_ascii_digit() || bytes[i] == b',') {
                i += 1;
            }
            if i + 1 < n && bytes[i] == b'.' && bytes[i + 1].is_ascii_digit() {
                i += 1;
                while i < n && bytes[i].is_ascii_digit() {
                    i += 1;
                }
            }
            let raw = &source[start..i];
            if let Some(d) = ExactDecimal::parse(raw) {
                if allow_ratio_percent_scale {
                    out.insert(d.scaled_pow10(2));
                    out.insert(d.scaled_pow10(-2));
                }
                out.insert(d);
            }
        } else {
            i += 1;
        }
    }
    out
}

/// Result of deterministic numeric provenance verification across visible visual text.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct NumericGroundingReport {
    pub passed: bool,
    pub checked_count: usize,
    pub ungrounded_tokens: Vec<String>,
}

/// Verify that every measured decimal/percentage displayed in a figure or slide traces
/// to `source_evidence` (supporting exact match and optional `[0,1]` ↔ `%` scaling, plus
/// common axis tick values like `0`, `0.0`, `0.5`, `1.0`, `100%`).
pub fn audit_numeric_grounding(
    visible_texts: &[String],
    source_evidence: &str,
    allow_ratio_percent_scale: bool,
) -> NumericGroundingReport {
    if source_evidence.trim().is_empty() {
        return NumericGroundingReport {
            passed: true,
            checked_count: 0,
            ungrounded_tokens: Vec::new(),
        };
    }
    let source_nums = all_source_numbers_set(source_evidence, allow_ratio_percent_scale);
    let mut checked = 0usize;
    let mut ungrounded = BTreeSet::new();

    for text in visible_texts {
        for tok in scan_measured_number_tokens(text) {
            let Some(dec) = ExactDecimal::parse(tok) else {
                continue;
            };
            // Skip universal canonical axis bounds / neutral ticks (0, 0.0, 0.5, 1.0, 100).
            if let Some(f) = dec.to_f64() {
                if matches!((f * 100.0).round() as i64, 0 | 25 | 50 | 75 | 100 | 10000) {
                    continue;
                }
            }
            checked += 1;
            let grounded = source_nums.contains(&dec)
                || (allow_ratio_percent_scale
                    && (source_nums.contains(&dec.scaled_pow10(2))
                        || source_nums.contains(&dec.scaled_pow10(-2))));
            if !grounded {
                ungrounded.insert(dec.display);
            }
        }
    }

    let ungrounded_tokens: Vec<String> = ungrounded.into_iter().collect();
    NumericGroundingReport {
        passed: ungrounded_tokens.is_empty(),
        checked_count: checked,
        ungrounded_tokens,
    }
}

/// Detect grounded numbers that existed in `seed_texts` but disappeared from `candidate_texts`
/// during a refinement/repair round unless explicitly mentioned in `feedback`.
pub fn audit_no_dropped_numbers(
    seed_texts: &[String],
    candidate_texts: &[String],
    feedback: &str,
) -> Vec<String> {
    let mut seed_nums = HashSet::new();
    for t in seed_texts {
        seed_nums.extend(measured_numbers_set(t));
    }
    let mut cand_nums = HashSet::new();
    for t in candidate_texts {
        cand_nums.extend(measured_numbers_set(t));
    }
    let fb_nums = measured_numbers_set(feedback);
    let mut dropped: Vec<ExactDecimal> = seed_nums
        .into_iter()
        .filter(|d| !cand_nums.contains(d) && !fb_nums.contains(d))
        .collect();
    dropped.sort();
    dropped.into_iter().map(|d| d.display).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catches_ungrounded_numbers_while_accepting_ratio_percent_scaling() {
        let source = "Our method reaches 0.782 accuracy on ToolHop versus 61.4% baseline (+16.8%).";
        let good = vec!["Ours: 78.2%".into(), "Baseline: 61.4%".into()];
        let r1 = audit_numeric_grounding(&good, source, true);
        assert!(r1.passed, "{r1:?}");

        let bad = vec!["Ours: 84.9%".into(), "Baseline: 61.4%".into()];
        let r2 = audit_numeric_grounding(&bad, source, true);
        assert!(!r2.passed);
        assert_eq!(r2.ungrounded_tokens, vec!["84.9"]);
    }

    #[test]
    fn detects_silently_dropped_numbers_across_refinement_rounds() {
        let seed = vec!["Recall lifted from 61.4% to 78.2% at 1.25ms.".into()];
        let cand = vec!["Recall lifted to 78.2%.".into()];
        let dropped = audit_no_dropped_numbers(&seed, &cand, "Fix title contrast");
        assert_eq!(dropped, vec!["1.25", "61.4"]);
    }
}
