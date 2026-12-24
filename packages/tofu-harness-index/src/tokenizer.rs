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

/// Streams normalized search terms from `text` into `emit` in deterministic order
/// without allocating intermediate token or segment `Vec` buffers.
pub(crate) fn for_each_token(text: &str, emit: &mut impl FnMut(&str)) {
    if text.is_empty() {
        return;
    }
    let mut scratch = String::new();
    // ASCII is NFKC-stable and never contains CJK: tokenize the raw bytes
    // directly instead of materializing a full `Vec<char>` via NFKC.
    if text.is_ascii() {
        for_each_ascii_token(text.as_bytes(), &mut |slice| {
            lowercase_ascii_into(slice, &mut scratch);
            if !scratch.is_empty() {
                emit(&scratch);
            }
        });
        return;
    }

    let chars: Vec<char> = text.nfkc().collect();
    let mut i = 0;

    while i < chars.len() {
        let ch = chars[i];
        if is_cjk(ch) {
            let start = i;
            while i < chars.len() && is_cjk(chars[i]) {
                i += 1;
            }
            emit_cjk_run(&chars[start..i], &mut scratch, emit);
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
            emit_compound_span(&chars[start..i], &mut scratch, emit);
        } else {
            i += 1;
        }
    }
}

/// Tokenizes `text` into an ordered, deterministic sequence of normalized search terms.
pub fn tokenize(text: &str) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut tokens = Vec::new();
    for_each_token(text, &mut |token| {
        tokens.push(token.to_owned());
    });
    tokens
}

/// Computes deterministic term frequency counts (`term -> tf`) for `text`.
pub fn term_frequencies(text: &str) -> HashMap<String, u32> {
    if text.is_empty() {
        return HashMap::new();
    }
    let mut counts: HashMap<String, u32> = HashMap::new();
    for_each_token(text, &mut |token| {
        if let Some(entry) = counts.get_mut(token) {
            *entry = entry.saturating_add(1);
        } else {
            counts.insert(token.to_owned(), 1);
        }
    });
    counts
}

/// Tokenizes `text` and returns `(total_token_count, ordered_term_frequencies)`.
///
/// Using a `BTreeMap` guarantees deterministic iteration order when writing posting keys
/// to transactional KV storage.
pub fn tokenize_with_counts(text: &str) -> (u32, BTreeMap<String, u32>) {
    if text.is_empty() {
        return (0, BTreeMap::new());
    }
    let mut total: u32 = 0;
    let mut counts: BTreeMap<String, u32> = BTreeMap::new();
    for_each_token(text, &mut |token| {
        total = total.saturating_add(1);
        if let Some(entry) = counts.get_mut(token) {
            *entry = entry.saturating_add(1);
        } else {
            counts.insert(token.to_owned(), 1);
        }
    });
    (total, counts)
}

fn emit_cjk_run(run: &[char], scratch: &mut String, emit: &mut impl FnMut(&str)) {
    for &ch in run {
        scratch.clear();
        scratch.push(ch);
        emit(scratch);
    }
    if run.len() >= 2 {
        for pair in run.windows(2) {
            scratch.clear();
            scratch.push(pair[0]);
            scratch.push(pair[1]);
            emit(scratch);
        }
    }
}

fn emit_compound_span(span: &[char], scratch: &mut String, emit: &mut impl FnMut(&str)) {
    let mut segment_count = 0usize;
    let mut total_subtokens = 0usize;
    let mut seg_start = 0usize;
    let mut idx = 0usize;

    let mut process_segment = |seg: &[char]| {
        segment_count += 1;
        let mut camel_parts = 0usize;
        for_each_camel_part(seg, &mut |part| {
            lowercase_chars_into(part, scratch);
            if !scratch.is_empty() {
                emit(scratch);
                total_subtokens += 1;
                camel_parts += 1;
            }
        });
        // If this segment itself decomposed via camelCase/PascalCase, retain the exact
        // lowercased segment symbol (e.g. `BTreeMap` -> `btreemap`) so both `BTreeMap`
        // and `std::collections::BTreeMap` match precisely.
        if camel_parts > 1 {
            lowercase_chars_into(seg, scratch);
            if !scratch.is_empty() {
                emit(scratch);
            }
        }
    };

    while idx < span.len() {
        if is_single_connector(span[idx]) {
            if idx > seg_start {
                process_segment(&span[seg_start..idx]);
            }
            idx += 1;
            seg_start = idx;
        } else if span[idx] == ':' && idx + 1 < span.len() && span[idx + 1] == ':' {
            if idx > seg_start {
                process_segment(&span[seg_start..idx]);
            }
            idx += 2;
            seg_start = idx;
        } else {
            idx += 1;
        }
    }
    if seg_start < span.len() {
        process_segment(&span[seg_start..]);
    }

    // Retain the full lowercased compound symbol when multiple connector-delimited segments
    // exist (e.g. `snake_case`, `kebab-case`, `bm25.rs`, `std::io::error`).
    if segment_count > 1 && total_subtokens >= 2 {
        lowercase_chars_into(span, scratch);
        if !scratch.is_empty() {
            emit(scratch);
        }
    }
}

/// Streams a pure alphanumeric identifier split on `camelCase`, `PascalCase`, and `ACRONYMWord`
/// boundaries while keeping letter+digit identifiers (`f32`, `u64`, `bm25`, `sha256`) intact.
fn for_each_camel_part<'a>(seg: &'a [char], emit: &mut impl FnMut(&'a [char])) {
    if seg.len() <= 1 {
        emit(seg);
        return;
    }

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
            emit(&seg[start..i]);
            start = i;
        }
    }

    emit(&seg[start..]);
}

fn lowercase_chars_into(chars: &[char], out: &mut String) {
    out.clear();
    for &ch in chars {
        for lc in ch.to_lowercase() {
            if lc != '\0' {
                out.push(lc);
            }
        }
    }
}

/// Byte-level streaming equivalent of the `Vec<char>` pipeline for ASCII input, where
/// NFKC is the identity, no CJK run can start, and case mapping is ASCII-only.
fn for_each_ascii_token<'a>(bytes: &'a [u8], emit: &mut impl FnMut(&'a [u8])) {
    #[inline]
    fn is_word(b: u8) -> bool {
        b.is_ascii_alphanumeric()
    }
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
            emit_compound_span_ascii(&bytes[start..i], emit);
        } else {
            i += 1;
        }
    }
}

#[inline]
fn lowercase_ascii_into(bytes: &[u8], out: &mut String) {
    out.clear();
    out.reserve(bytes.len());
    for &b in bytes {
        let lc = b.to_ascii_lowercase();
        if lc != 0 {
            out.push(lc as char);
        }
    }
}

fn split_camel_case_ascii<'a>(seg: &'a [u8], emit: &mut impl FnMut(&'a [u8])) -> usize {
    if seg.len() <= 1 {
        emit(seg);
        return 1;
    }
    let mut count = 0usize;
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
            emit(&seg[start..i]);
            count += 1;
            start = i;
        }
    }
    emit(&seg[start..]);
    count + 1
}

fn emit_compound_span_ascii<'a>(span: &'a [u8], emit: &mut impl FnMut(&'a [u8])) {
    let mut segment_count = 0usize;
    let mut total_subtokens = 0usize;
    let mut seg_start = 0usize;
    let mut idx = 0usize;

    let mut process_segment = |seg: &'a [u8]| {
        segment_count += 1;
        let parts = split_camel_case_ascii(seg, &mut |part| {
            if !part.is_empty() {
                emit(part);
                total_subtokens += 1;
            }
        });
        if parts > 1 && !seg.is_empty() {
            emit(seg);
        }
    };

    while idx < span.len() {
        if is_single_connector(span[idx] as char) {
            if idx > seg_start {
                process_segment(&span[seg_start..idx]);
            }
            idx += 1;
            seg_start = idx;
        } else if span[idx] == b':' && idx + 1 < span.len() && span[idx + 1] == b':' {
            if idx > seg_start {
                process_segment(&span[seg_start..idx]);
            }
            idx += 2;
            seg_start = idx;
        } else {
            idx += 1;
        }
    }
    if seg_start < span.len() {
        process_segment(&span[seg_start..]);
    }

    if segment_count > 1 && total_subtokens >= 2 && !span.is_empty() {
        emit(span);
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

    #[test]
    fn streaming_tokenizer_counts_match_materialize_parity() {
        let samples = [
            "parseHttpResponse HTTPServerConfig std::collections::BTreeMap parseHttpResponse",
            "snake_case kebab-case src/bm25.rs snake_case rust\0kv",
            "向量数据库 parseHttpResponse_v2 std::io::Error 向量数据库",
        ];
        for sample in samples {
            let tokens = tokenize(sample);
            let (total, btree_counts) = tokenize_with_counts(sample);
            let hash_counts = term_frequencies(sample);
            assert_eq!(total as usize, tokens.len());

            let mut expected = BTreeMap::new();
            for tok in &tokens {
                *expected.entry(tok.clone()).or_insert(0u32) += 1;
            }
            assert_eq!(btree_counts, expected);
            assert_eq!(
                hash_counts,
                expected.into_iter().collect::<HashMap<String, u32>>()
            );
        }
    }
}
