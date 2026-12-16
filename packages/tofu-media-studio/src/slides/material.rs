//! Lossless source material evidence card splitter & exact number extractor
//! (`packages/tofu-media-studio/src`).

use std::collections::HashSet;
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Value};

use crate::common::{py_str_or_empty, ExactDecimal};

fn heading_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\s{0,3}#{1,6}\s+(.*?)\s*#*\s*$").expect("valid regex"))
}

fn list_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\s*(?:[-*+•]|\d+[.)、])\s+").expect("valid regex"))
}

fn table_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\s*\|.*\|\s*$").expect("valid regex"))
}

fn table_rule_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^\s*\|?\s*:?-{2,}:?\s*(?:\|\s*:?-{2,}:?\s*)*\|?\s*$").expect("valid regex")
    })
}

fn caption_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^\s*(?:Figure|Fig\.|Table|图|表)\s*\d+[a-z]?\s*[:：.]")
            .expect("valid regex")
    })
}

/// Split material into verbatim evidence units `M1..Mn` with nearest headings.
pub fn material_cards(text: &str) -> Vec<Value> {
    let mut cards: Vec<Value> = Vec::new();
    let mut heading = String::new();
    let mut paragraph: Vec<&str> = Vec::new();
    let mut table_header = String::new();

    let emit = |cards: &mut Vec<Value>, heading: &str, unit: &str| {
        let u = unit.trim();
        if !u.is_empty() {
            let id = format!("M{}", cards.len() + 1);
            cards.push(json!({
                "id": id,
                "kind": "material",
                "section": heading,
                "point": u,
            }));
        }
    };

    let flush = |cards: &mut Vec<Value>, heading: &str, paragraph: &mut Vec<&str>| {
        if !paragraph.is_empty() {
            let joined = paragraph
                .iter()
                .map(|l| l.trim())
                .collect::<Vec<_>>()
                .join(" ");
            emit(cards, heading, &joined);
            paragraph.clear();
        }
    };

    for line in python_splitlines(text) {
        if let Some(caps) = heading_re().captures(line) {
            flush(&mut cards, &heading, &mut paragraph);
            heading = caps
                .get(1)
                .map(|m| m.as_str().trim())
                .unwrap_or("")
                .to_owned();
            table_header.clear();
            continue;
        }
        if line.trim().is_empty() {
            flush(&mut cards, &heading, &mut paragraph);
            table_header.clear();
            continue;
        }
        if table_re().is_match(line) {
            flush(&mut cards, &heading, &mut paragraph);
            if table_rule_re().is_match(line) {
                continue;
            }
            if table_header.is_empty() {
                table_header = line.trim().to_owned();
                emit(&mut cards, &heading, &table_header);
            } else {
                let row_unit = format!("{table_header}\n{}", line.trim());
                emit(&mut cards, &heading, &row_unit);
            }
            continue;
        }
        table_header.clear();
        if list_re().is_match(line) || caption_re().is_match(line) {
            flush(&mut cards, &heading, &mut paragraph);
            paragraph.push(line);
            continue;
        }
        paragraph.push(line);
    }
    flush(&mut cards, &heading, &mut paragraph);
    cards
}

/// Python-compatible `.splitlines()` handling `\r\n`, `\n`, `\r`.
pub fn python_splitlines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    let bytes = text.as_bytes();
    let mut lines = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\r' => {
                lines.push(&text[start..i]);
                if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                    i += 2;
                } else {
                    i += 1;
                }
                start = i;
            }
            b'\n' => {
                lines.push(&text[start..i]);
                i += 1;
                start = i;
            }
            _ => i += 1,
        }
    }
    if start < bytes.len() {
        lines.push(&text[start..]);
    }
    lines
}

/// Outline-prompt listing: one `[M#] (§ heading) text` line per unit.
pub fn format_material_cards(cards: &[Value]) -> String {
    let mut lines = Vec::with_capacity(cards.len());
    for card in cards {
        let id = py_str_or_empty(card.get("id"));
        let sec = py_str_or_empty(card.get("section"));
        let point = py_str_or_empty(card.get("point"));
        if sec.is_empty() {
            lines.push(format!("[{id}] {point}"));
        } else {
            lines.push(format!("[{id}] (§ {sec}) {point}"));
        }
    }
    lines.join("\n")
}

/// Exact scanner implementing Python `material.NUMBER_RE`:
/// `r'(?<![A-Za-z0-9_.,])(?:\d{1,3}(?:,\d{3})+|\d+)(?:\.\d+)?|(?<![A-Za-z0-9_])\.\d+'`
pub fn scan_material_number_tokens(text: &str) -> Vec<&str> {
    let bytes = text.as_bytes();
    let n = bytes.len();
    let mut out = Vec::new();
    let mut i = 0;
    while i < n {
        let prev = if i > 0 { Some(bytes[i - 1]) } else { None };
        let b = bytes[i];
        // Branch 1: (?<![A-Za-z0-9_.,])(?:\d{1,3}(?:,\d{3})+|\d+)(?:\.\d+)?
        if b.is_ascii_digit() {
            let blocked = prev
                .is_some_and(|p| p.is_ascii_alphanumeric() || p == b'_' || p == b'.' || p == b',');
            if !blocked {
                if let Some(end) = match_grouped_or_plain_int(bytes, i) {
                    let mut end = end;
                    // Optional fractional part (?:\.\d+)?
                    if end + 1 < n && bytes[end] == b'.' && bytes[end + 1].is_ascii_digit() {
                        end += 1;
                        while end < n && bytes[end].is_ascii_digit() {
                            end += 1;
                        }
                    }
                    out.push(&text[i..end]);
                    i = end;
                    continue;
                }
            }
        }
        // Branch 2: (?<![A-Za-z0-9_])\.\d+
        if b == b'.' && i + 1 < n && bytes[i + 1].is_ascii_digit() {
            let blocked = prev.is_some_and(|p| p.is_ascii_alphanumeric() || p == b'_');
            if !blocked {
                let mut end = i + 1;
                while end < n && bytes[end].is_ascii_digit() {
                    end += 1;
                }
                out.push(&text[i..end]);
                i = end;
                continue;
            }
        }
        i += 1;
    }
    out
}

fn match_grouped_or_plain_int(bytes: &[u8], start: usize) -> Option<usize> {
    let n = bytes.len();
    // Try grouped: \d{1,3}(?:,\d{3})+
    let mut d = start;
    while d < n && bytes[d].is_ascii_digit() && d - start < 3 {
        d += 1;
    }
    if d > start && d + 3 < n && bytes[d] == b',' && is_3_digits(bytes, d + 1) {
        let mut g = d;
        while g + 3 < n && bytes[g] == b',' && is_3_digits(bytes, g + 1) {
            g += 4;
        }
        // Check if Python regex would match grouped or greedy digits:
        // In Python regex `(?:\d{1,3}(?:,\d{3})+|\d+)`, alternation is ordered!
        //Wait: for `1234,567`, `\d{1,3}` matches `123` which is followed by `4`, NOT `,`,
        // so grouped fails unless the first 1..3 digits are immediately followed by `,`!
        // Wait: if `1234,567` has `4` at start+3, `d - start == 3` stopped at `4` so `bytes[d] != b','`.
        // What about `12,345`? `d` stopped at `,` (d - start = 2 <= 3) and `bytes[d] == b','`!
        return Some(g);
    }
    // Plain \d+
    let mut p = start;
    while p < n && bytes[p].is_ascii_digit() {
        p += 1;
    }
    if p > start {
        Some(p)
    } else {
        None
    }
}

fn is_3_digits(bytes: &[u8], pos: usize) -> bool {
    pos + 2 < bytes.len()
        && bytes[pos].is_ascii_digit()
        && bytes[pos + 1].is_ascii_digit()
        && bytes[pos + 2].is_ascii_digit()
}

/// Extract exact decimal values from texts.
pub fn evidence_numbers_set<'a, I: IntoIterator<Item = &'a str>>(
    texts: I,
) -> HashSet<ExactDecimal> {
    let mut out = HashSet::new();
    for text in texts {
        for tok in scan_material_number_tokens(text) {
            if let Some(d) = ExactDecimal::parse(tok) {
                out.insert(d);
            }
        }
    }
    out
}

/// Extract unique exact decimal strings (Python `Decimal` display strings) for RPC.
pub fn evidence_number_strings(texts: &[String]) -> Vec<String> {
    let set = evidence_numbers_set(texts.iter().map(String::as_str));
    let mut vals: Vec<ExactDecimal> = set.into_iter().collect();
    vals.sort();
    vals.into_iter().map(|d| d.display).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_material_number_scan() {
        let toks = scan_material_number_tokens("17,303 · 2.8 · .5 · 95.4% · −20.8 · v1.2 · a.5");
        assert_eq!(toks, vec!["17,303", "2.8", ".5", "95.4", "20.8"]);
    }

    #[test]
    fn test_material_cards_table_and_caption() {
        let src =
            "# Results\n| A | B |\n|---|---|\n| x | 1 |\nFigure 1: accuracy 95.4%\nBody line.";
        let cards = material_cards(src);
        assert_eq!(cards.len(), 3);
        assert_eq!(cards[0]["id"], "M1");
        assert_eq!(cards[1]["point"], "| A | B |\n| x | 1 |");
        assert_eq!(cards[2]["point"], "Figure 1: accuracy 95.4% Body line.");
    }
}
