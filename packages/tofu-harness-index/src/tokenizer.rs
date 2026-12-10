//! Multilingual Unicode NFKC + CJK + code-aware tokenizer.
//!
//! # Responsibility
//!
//! Transforms arbitrary UTF-8 text (natural language across Latin/European/CJK scripts,
//! technical documentation, and source code) into a deterministic stream of normalized
//! search terms and exact term frequency counts.
//!
//! # Pipeline & Invariants
//!
//! 1. **Unicode NFKC normalization** (preserving original letter casing for identifier split
//!    detection, while folding fullwidth Latin, ligatures, and compatibility forms).
//! 2. **Code-aware identifier splitting + exact symbol retention**:
//!    - Splits `snake_case`, `kebab-case`, `dotted.names`, `scoped::paths`, `camelCase`,
//!      `PascalCase`, and `AcronymWord` boundaries (`HTTPServer` -> `http`, `server`).
//!    - Preserves alphanumerics like `f32`, `u64`, `bm25`, `sha256` intact.
//!    - Retains the lowercased exact compound symbol whenever a span decomposes into 2+
//!      parts (so exact symbol queries outrank partial matches).
//! 3. **Dictionary-free CJK indexing**:
//!    - Contiguous Han / Hiragana / Katakana / Hangul runs emit both **unigrams** and
//!      **overlapping bigrams**, delivering high precision on multi-character terms and
//!      high recall on single-character or compound sub-queries with zero external dictionary.
//! 4. **Key-safety invariant**:
//!    - No emitted token is ever empty or contains a NUL (`\0`) byte, ensuring injective
//!      posting-key encoding (`<prefix>/post/<term>\0<doc_id>`).

use std::collections::{BTreeMap, HashMap};

use unicode_normalization::UnicodeNormalization;

/// Returns `true` if `ch` belongs to a CJK script (Han, Hiragana, Katakana, or Hangul)
/// that benefits from unigram + bigram segmentation rather than whitespace splitting.
#[inline]
pub fn is_cjk(ch: char) -> bool {
    matches!(
        ch as u32,
        0x1100..=0x11FF   // Hangul Jamo
        | 0x3040..=0x309F // Hiragana
        | 0x30A0..=0x30FF // Katakana
        | 0x3130..=0x318F // Hangul Compatibility Jamo
        | 0x31F0..=0x31FF // Katakana Phonetic Extensions
        | 0x3400..=0x4DBF // CJK Unified Ideographs Extension A
        | 0x4E00..=0x9FFF // CJK Unified Ideographs
        | 0xAC00..=0xD7AF // Hangul Syllables
        | 0xF900..=0xFAFF // CJK Compatibility Ideographs
        | 0x20000..=0x2CEAF // CJK Unified Ideographs Extensions B-F
    )
}

#[inline]
fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() && !is_cjk(ch)
}

#[inline]
fn is_single_connector(ch: char) -> bool {
    matches!(ch, '_' | '-' | '.')
}

/// Tokenizes `text` into an ordered, deterministic sequence of normalized search terms.
pub fn tokenize(text: &str) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    // ASCII is NFKC-stable and never contains CJK: tokenize the raw bytes
    // directly instead of materializing a full `Vec<char>` via NFKC.
    if text.is_ascii() {
        return tokenize_ascii(text.as_bytes());
    }

    let chars: Vec<char> = text.nfkc().collect();
    let mut tokens = Vec::new();
    let mut i = 0;

    while i < chars.len() {
        let ch = chars[i];
        if is_cjk(ch) {
            let start = i;
            while i < chars.len() && is_cjk(chars[i]) {
                i += 1;
            }
            emit_cjk_run(&chars[start..i], &mut tokens);
        } else if is_word_char(ch) {
            let start = i;
            i += 1;
            while i < chars.len() {
                if is_word_char(chars[i]) {
                    i += 1;
                } else if is_single_connector(chars[i])
                    && i + 1 < chars.len()
                    && is_word_char(chars[i + 1])
                {
                    i += 2;
                } else if chars[i] == ':'
                    && i + 2 < chars.len()
                    && chars[i + 1] == ':'
                    && is_word_char(chars[i + 2])
                {
                    i += 3;
                } else {
                    break;
                }
            }
            emit_compound_span(&chars[start..i], &mut tokens);
        } else {
            i += 1;
        }
    }

    tokens
}

/// Computes deterministic term frequency counts (`term -> tf`) for `text`.
pub fn term_frequencies(text: &str) -> HashMap<String, u32> {
    let tokens = tokenize(text);
    let mut counts: HashMap<String, u32> = HashMap::with_capacity(tokens.len());
    for token in tokens {
        let entry = counts.entry(token).or_insert(0);
        *entry = entry.saturating_add(1);
    }
    counts
}

/// Tokenizes `text` and returns `(total_token_count, ordered_term_frequencies)`.
///
/// Using a `BTreeMap` guarantees deterministic iteration order when writing posting keys
/// to transactional KV storage.
pub fn tokenize_with_counts(text: &str) -> (u32, BTreeMap<String, u32>) {
    let tokens = tokenize(text);
    let total = u32::try_from(tokens.len()).unwrap_or(u32::MAX);
    let mut counts: BTreeMap<String, u32> = BTreeMap::new();
    for token in tokens {
        let entry = counts.entry(token).or_insert(0);
        *entry = entry.saturating_add(1);
    }
    (total, counts)
}

fn emit_cjk_run(run: &[char], out: &mut Vec<String>) {
    for &ch in run {
        let mut s = String::with_capacity(ch.len_utf8());
        s.push(ch);
        out.push(s);
    }
    if run.len() >= 2 {
        for pair in run.windows(2) {
            let mut bigram = String::with_capacity(pair[0].len_utf8() + pair[1].len_utf8());
            bigram.push(pair[0]);
            bigram.push(pair[1]);
            out.push(bigram);
        }
    }
}

fn emit_compound_span(span: &[char], out: &mut Vec<String>) {
    // Split span on internal connectors (`_`, `-`, `.`, `::`) into pure word segments.
    let mut segments: Vec<&[char]> = Vec::new();
    let mut seg_start = 0;
    let mut idx = 0;
    while idx < span.len() {
        if is_single_connector(span[idx]) {
            if idx > seg_start {
                segments.push(&span[seg_start..idx]);
            }
            idx += 1;
            seg_start = idx;
        } else if span[idx] == ':' && idx + 1 < span.len() && span[idx + 1] == ':' {
            if idx > seg_start {
                segments.push(&span[seg_start..idx]);
            }
            idx += 2;
            seg_start = idx;
        } else {
            idx += 1;
        }
    }
    if seg_start < span.len() {
        segments.push(&span[seg_start..]);
    }

    let mut total_subtokens = 0usize;
    let multi_segment = segments.len() > 1;

    for seg in &segments {
        let camel_parts = split_camel_case(seg);
        let had_camel_split = camel_parts.len() > 1;
        for part in camel_parts {
            let lowered = lowercase_chars(part);
            if !lowered.is_empty() {
                out.push(lowered);
                total_subtokens += 1;
            }
        }
        // If this segment itself decomposed via camelCase/PascalCase, retain the exact
        // lowercased segment symbol (e.g. `BTreeMap` -> `btreemap`) so both `BTreeMap`
        // and `std::collections::BTreeMap` match precisely.
        if had_camel_split {
            let exact_seg = lowercase_chars(seg);
            if !exact_seg.is_empty() {
                out.push(exact_seg);
            }
        }
    }

    // Retain the full lowercased compound symbol when multiple connector-delimited segments
    // exist (e.g. `snake_case`, `kebab-case`, `bm25.rs`, `std::io::error`).
    if multi_segment && total_subtokens >= 2 {
        let exact_compound = lowercase_chars(span);
        if !exact_compound.is_empty() {
            out.push(exact_compound);
        }
    }
}

/// Splits a pure alphanumeric identifier on `camelCase`, `PascalCase`, and `ACRONYMWord`
/// boundaries while keeping letter+digit identifiers (`f32`, `u64`, `bm25`, `sha256`) intact.
fn split_camel_case(seg: &[char]) -> Vec<&[char]> {
    if seg.len() <= 1 {
        return vec![seg];
    }

    let mut parts = Vec::new();
    let mut start = 0;

    for i in 1..seg.len() {
        let curr = seg[i];
        let prev = seg[i - 1];
        let next = seg.get(i + 1).copied();

        let split_before = curr.is_uppercase()
            && (prev.is_lowercase()
                || prev.is_numeric()
                || (prev.is_uppercase() && next.is_some_and(char::is_lowercase)));

        if split_before {
            parts.push(&seg[start..i]);
            start = i;
        }
    }

    parts.push(&seg[start..]);
    parts
}

fn lowercase_chars(chars: &[char]) -> String {
    let byte_len: usize = chars.iter().map(|c| c.len_utf8()).sum();
    let mut out = String::with_capacity(byte_len);
    for &ch in chars {
        for lc in ch.to_lowercase() {
            if lc != '\0' {
                out.push(lc);
            }
        }
    }
    out
}

/// Byte-level equivalent of the `Vec<char>` pipeline for ASCII input, where
/// NFKC is the identity, no CJK run can start, and case mapping is ASCII-only.
fn tokenize_ascii(bytes: &[u8]) -> Vec<String> {
    #[inline]
    fn is_word(b: u8) -> bool {
        b.is_ascii_alphanumeric()
    }
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if is_word(b) {
            let start = i;
            i += 1;
            while i < bytes.len() {
                if is_word(bytes[i]) {
                    i += 1;
                } else if is_single_connector(bytes[i] as char)
                    && i + 1 < bytes.len()
                    && is_word(bytes[i + 1])
                {
                    i += 2;
                } else if bytes[i] == b':'
                    && i + 2 < bytes.len()
                    && bytes[i + 1] == b':'
                    && is_word(bytes[i + 2])
                {
                    i += 3;
                } else {
                    break;
                }
            }
            emit_compound_span_ascii(&bytes[start..i], &mut tokens);
        } else {
            i += 1;
        }
    }
    tokens
}

fn lowercase_ascii(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        let lc = b.to_ascii_lowercase();
        if lc != 0 {
            out.push(lc as char);
        }
    }
    out
}

fn split_camel_case_ascii(seg: &[u8]) -> Vec<&[u8]> {
    if seg.len() <= 1 {
        return vec![seg];
    }
    let mut parts = Vec::new();
    let mut start = 0;
    for i in 1..seg.len() {
        let curr = seg[i];
        let prev = seg[i - 1];
        let next = seg.get(i + 1).copied();
        let split_before = curr.is_ascii_uppercase()
            && (prev.is_ascii_lowercase()
                || prev.is_ascii_digit()
                || (prev.is_ascii_uppercase() && next.is_some_and(|b| b.is_ascii_lowercase())));
        if split_before {
            parts.push(&seg[start..i]);
            start = i;
        }
    }
    parts.push(&seg[start..]);
    parts
}

fn emit_compound_span_ascii(span: &[u8], out: &mut Vec<String>) {
    let mut segments: Vec<&[u8]> = Vec::new();
    let mut seg_start = 0;
    let mut idx = 0;
    while idx < span.len() {
        if is_single_connector(span[idx] as char) {
            if idx > seg_start {
                segments.push(&span[seg_start..idx]);
            }
            idx += 1;
            seg_start = idx;
        } else if span[idx] == b':' && idx + 1 < span.len() && span[idx + 1] == b':' {
            if idx > seg_start {
                segments.push(&span[seg_start..idx]);
            }
            idx += 2;
            seg_start = idx;
        } else {
            idx += 1;
        }
    }
    if seg_start < span.len() {
        segments.push(&span[seg_start..]);
    }

    let mut total_subtokens = 0usize;
    let multi_segment = segments.len() > 1;

    for seg in &segments {
        let camel_parts = split_camel_case_ascii(seg);
        let had_camel_split = camel_parts.len() > 1;
        for part in camel_parts {
            let lowered = lowercase_ascii(part);
            if !lowered.is_empty() {
                out.push(lowered);
                total_subtokens += 1;
            }
        }
        if had_camel_split {
            let exact_seg = lowercase_ascii(seg);
            if !exact_seg.is_empty() {
                out.push(exact_seg);
            }
        }
    }

    if multi_segment && total_subtokens >= 2 {
        let exact_compound = lowercase_ascii(span);
        if !exact_compound.is_empty() {
            out.push(exact_compound);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn camel_case_pascal_case_and_acronyms() {
        assert_eq!(
            tokenize("parseHttpResponse"),
            vec!["parse", "http", "response", "parsehttpresponse"]
        );
        assert_eq!(
            tokenize("HTTPServerConfig"),
            vec!["http", "server", "config", "httpserverconfig"]
        );
        assert_eq!(
            tokenize("XMLHttpRequest"),
            vec!["xml", "http", "request", "xmlhttprequest"]
        );
        assert_eq!(tokenize("getV2Api"), vec!["get", "v2", "api", "getv2api"]);
        // Technical alphanumeric identifiers stay intact without spurious splits.
        assert_eq!(
            tokenize("BM25 HNSW f32 u64 sha256"),
            vec!["bm25", "hnsw", "f32", "u64", "sha256"]
        );
    }

    #[test]
    fn snake_case_kebab_case_dotted_and_scoped_paths() {
        assert_eq!(
            tokenize("upsert_document"),
            vec!["upsert", "document", "upsert_document"]
        );
        assert_eq!(
            tokenize("tofu-harness-index"),
            vec!["tofu", "harness", "index", "tofu-harness-index"]
        );
        assert_eq!(
            tokenize("src/bm25.rs"),
            vec!["src", "bm25", "rs", "bm25.rs"]
        );
        assert_eq!(
            tokenize("std::collections::BTreeMap"),
            vec![
                "std",
                "collections",
                "b",
                "tree",
                "map",
                "btreemap",
                "std::collections::btreemap"
            ]
        );
        // Trailing sentence punctuation is NOT treated as an internal connector.
        assert_eq!(
            tokenize("Hello, world. Next!"),
            vec!["hello", "world", "next"]
        );
        // Leading/trailing underscores cleanly strip to the identifier.
        assert_eq!(tokenize("__init__ _private"), vec!["init", "private"]);
    }

    #[test]
    fn unicode_nfkc_and_european_scripts() {
        // Fullwidth Latin + fullwidth digits + ligature ﬁ + decomposed accent e\u{0301}
        let tokens = tokenize("ＡＢＣ １２３ ﬁle cafe\u{0301} naïve поиск");
        assert_eq!(tokens, vec!["abc", "123", "file", "café", "naïve", "поиск"]);
    }

    #[test]
    fn cjk_unigrams_and_bigrams() {
        assert_eq!(
            tokenize("向量数据库"),
            vec!["向", "量", "数", "据", "库", "向量", "量数", "数据", "据库"]
        );
        // Single CJK character emits just its unigram.
        assert_eq!(tokenize("锁"), vec!["锁"]);
        // Japanese + Korean + Latin mixed stream.
        let mixed = tokenize("生成AI 検索エンジン 한국어 generate_image");
        assert!(mixed.contains(&"生成".to_string()));
        assert!(mixed.contains(&"ai".to_string()));
        assert!(mixed.contains(&"検索".to_string()));
        assert!(mixed.contains(&"エン".to_string()));
        assert!(mixed.contains(&"ンジ".to_string()));
        assert!(mixed.contains(&"ジン".to_string()));
        assert!(mixed.contains(&"한국".to_string()));
        assert!(mixed.contains(&"국어".to_string()));
        assert!(mixed.contains(&"generate".to_string()));
        assert!(mixed.contains(&"image".to_string()));
        assert!(mixed.contains(&"generate_image".to_string()));
    }

    #[test]
    fn term_frequencies_and_nul_safety() {
        let tf = term_frequencies("rust\0kv rust_kv rust");
        assert_eq!(tf.get("rust"), Some(&3));
        assert_eq!(tf.get("kv"), Some(&2));
        assert_eq!(tf.get("rust_kv"), Some(&1));
        for key in tf.keys() {
            assert!(!key.is_empty());
            assert!(!key.as_bytes().contains(&0));
        }
    }

    #[test]
    fn empty_and_punctuation_only_inputs() {
        assert!(tokenize("").is_empty());
        assert!(tokenize("   ... --- ___ ::: !!!   ").is_empty());
        assert!(term_frequencies("").is_empty());
    }
}
