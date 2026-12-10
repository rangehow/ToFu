//! Port of the shingle and grouping kernels of `tofu_search/search/dedup.py`.
//!
//! The Python module keeps request-owned row handling (evidence merges,
//! logging, listing attachment); these functions only decide group membership.

use std::collections::HashSet;

use rustc_hash::FxHashMap;

use crate::chars::{is_space, is_word, lower};

/// The dedup module's CJK class (same code points as the lexical class).
fn is_cjk(c: char) -> bool {
    crate::lexical::is_cjk(c)
}

/// `_text_to_shingles`: word tokens plus CJK character bigrams.
///
/// Single pass over the lowered text: CJK bigrams are emitted from the
/// previous CJK character and only the first six CJK characters are
/// retained (for the `< 6` unigram rule), instead of materializing the
/// whole text as `Vec<char>` plus a second filtered CJK vector.
pub fn text_shingles(text: &str) -> HashSet<String> {
    let lowered = lower(text);
    let mut tokens = HashSet::new();
    let mut cjk_count = 0usize;
    let mut cjk_head: Vec<char> = Vec::new();
    let mut prev_cjk: Option<char> = None;
    // CJK -> space, then [^\w\s] -> space, then str.split().
    let mut word = String::new();
    let mut word_len = 0usize;
    for c in lowered.chars() {
        if is_cjk(c) {
            cjk_count += 1;
            if cjk_head.len() < 6 {
                cjk_head.push(c);
            }
            if let Some(prev) = prev_cjk {
                let mut pair = String::with_capacity(prev.len_utf8() + c.len_utf8());
                pair.push(prev);
                pair.push(c);
                tokens.insert(pair);
            }
            prev_cjk = Some(c);
        }
        let separator = is_cjk(c) || is_space(c) || !is_word(c);
        if separator {
            if word_len > 1 {
                tokens.insert(std::mem::take(&mut word));
            } else {
                word.clear();
            }
            word_len = 0;
        } else {
            word.push(c);
            word_len += 1;
        }
    }
    if word_len > 1 {
        tokens.insert(word);
    }
    if cjk_count > 0 && cjk_count < 6 {
        tokens.extend(cjk_head.iter().map(|c| c.to_string()));
    }
    tokens
}

/// The word runs and CJK characters `_full_text_shingles` draws trigrams from.
fn full_text_parts(text: &str) -> (Vec<String>, Vec<char>) {
    if text.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let body = match text.find("--- Page Links ---") {
        Some(marker) => &text[..marker],
        None => text,
    };
    let char_count = body.chars().count();
    let bounded: std::borrow::Cow<str> = if char_count > 28_000 {
        let head_end = body
            .char_indices()
            .nth(24_000)
            .map_or(body.len(), |(i, _)| i);
        let tail_start = body
            .char_indices()
            .nth(char_count - 4_000)
            .map_or(body.len(), |(i, _)| i);
        format!("{}\n{}", &body[..head_end], &body[tail_start..]).into()
    } else {
        body.into()
    };
    let lowered = lower(&bounded);
    let mut latin: Vec<String> = Vec::new();
    let mut cjk: Vec<char> = Vec::new();
    let mut run = String::new();
    for c in lowered.chars() {
        if matches!(c, 'a'..='z' | '0'..='9' | '_') {
            run.push(c);
            continue;
        }
        if run.len() >= 2 {
            latin.push(std::mem::take(&mut run));
        } else {
            run.clear();
        }
        if is_cjk(c) {
            cjk.push(c);
        }
    }
    if run.len() >= 2 {
        latin.push(run);
    }
    (latin, cjk)
}

/// `_full_text_shingles`: word and CJK trigrams for near-copy detection.
pub fn full_text_shingles(text: &str) -> HashSet<String> {
    let (latin, cjk) = full_text_parts(text);
    let mut shingles = HashSet::new();
    for window in latin.windows(3) {
        shingles.insert(format!("w:{}", window.join("\x1f")));
    }
    for window in cjk.windows(3) {
        let mut s = String::from("c:");
        s.extend(window);
        shingles.insert(s);
    }
    shingles
}

/// Exact shingle identities as sorted integers. Word runs contain no `\x1f`,
/// so a word trigram is identified by its three interned words; a CJK
/// trigram by its three code points; bit 127 separates the two namespaces.
fn full_text_fingerprint(text: &str, words: &mut FxHashMap<String, u32>) -> Vec<u128> {
    let (latin, cjk) = full_text_parts(text);
    let ids: Vec<u128> = latin
        .into_iter()
        .map(|word| {
            let next = words.len() as u32;
            u128::from(*words.entry(word).or_insert(next))
        })
        .collect();
    let mut fingerprint: Vec<u128> = ids
        .windows(3)
        .map(|w| (w[0] << 64) | (w[1] << 32) | w[2])
        .chain(cjk.windows(3).map(|w| {
            (1u128 << 127) | (u128::from(w[0]) << 64) | (u128::from(w[1]) << 32) | u128::from(w[2])
        }))
        .collect();
    fingerprint.sort_unstable();
    fingerprint.dedup();
    fingerprint
}

fn sorted_jaccard<T: Ord>(a: &[T], b: &[T]) -> f64 {
    let (mut i, mut j, mut common) = (0, 0, 0usize);
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                common += 1;
                i += 1;
                j += 1;
            }
        }
    }
    common as f64 / (a.len() + b.len() - common) as f64
}

/// Exact length-ratio bound: Jaccard similarity never exceeds
/// `min(|a|, |b|) / max(|a|, |b|)` (intersection <= min, union >= max), so
/// when that bound is below `threshold` the merge cannot reach it and is
/// skipped without changing any decision.
fn lengths_can_reach(a_len: usize, b_len: usize, threshold: f64) -> bool {
    let (min, max) = if a_len <= b_len {
        (a_len, b_len)
    } else {
        (b_len, a_len)
    };
    max > 0 && (min as f64) / (max as f64) >= threshold
}

/// `text_shingles` identities as sorted interned integers, so group
/// comparisons merge integer slices instead of re-hashing every shingle
/// string against every representative. The shingle set itself is
/// unchanged (it remains the `text_shingles` wire operation).
fn text_shingle_fingerprint(text: &str, words: &mut FxHashMap<String, u32>) -> Vec<u32> {
    let mut ids: Vec<u32> = text_shingles(text)
        .into_iter()
        .map(|shingle| {
            let next = words.len() as u32;
            *words.entry(shingle).or_insert(next)
        })
        .collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

/// `group_by_content` membership: each input index joins the first group
/// whose representative reaches `threshold`; returns indices per group.
pub fn group_indices(texts: &[&str], threshold: f64) -> Vec<Vec<usize>> {
    let mut words = FxHashMap::default();
    let fingerprints: Vec<Vec<u32>> = texts
        .iter()
        .map(|t| text_shingle_fingerprint(t, &mut words))
        .collect();
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for (index, current) in fingerprints.iter().enumerate() {
        match groups.iter_mut().find(|group| {
            let representative = &fingerprints[group[0]];
            if current.is_empty() || representative.is_empty() {
                // The retired HashSet jaccard returned 0.0 for empty input.
                0.0 >= threshold
            } else {
                lengths_can_reach(current.len(), representative.len(), threshold)
                    && sorted_jaccard(current, representative) >= threshold
            }
        }) {
            Some(group) => group.push(index),
            None => groups.push(vec![index]),
        }
    }
    groups
}

/// `dedup_by_full_content` decisions: `None` keeps the row, `Some(k)` names
/// the kept position it duplicates. Empty fingerprints are never duplicates.
pub fn full_content_duplicates(texts: &[&str], threshold: f64) -> Vec<Option<usize>> {
    let mut words = FxHashMap::default();
    let fingerprints: Vec<Vec<u128>> = texts
        .iter()
        .map(|t| full_text_fingerprint(t, &mut words))
        .collect();
    let mut kept: Vec<usize> = Vec::new();
    let mut decisions = Vec::with_capacity(texts.len());
    for (index, fingerprint) in fingerprints.iter().enumerate() {
        let duplicate_of = if fingerprint.is_empty() {
            None
        } else {
            kept.iter().position(|&k| {
                !fingerprints[k].is_empty()
                    && lengths_can_reach(fingerprint.len(), fingerprints[k].len(), threshold)
                    && sorted_jaccard(fingerprint, &fingerprints[k]) >= threshold
            })
        };
        if duplicate_of.is_none() {
            kept.push(index);
        }
        decisions.push(duplicate_of);
    }
    decisions
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shingles_match_materialized_reference() {
        // Oracle: the retired implementation materialized the lowered text
        // as Vec<char> plus a filtered CJK vector. The streaming version
        // must produce the identical set, including the < 6 CJK unigram rule.
        fn reference(text: &str) -> HashSet<String> {
            let lowered: Vec<char> = lower(text).chars().collect();
            let mut tokens = HashSet::new();
            let cjk: Vec<char> = lowered.iter().copied().filter(|&c| is_cjk(c)).collect();
            if !cjk.is_empty() {
                for pair in cjk.windows(2) {
                    tokens.insert(pair.iter().collect());
                }
                if cjk.len() < 6 {
                    tokens.extend(cjk.iter().map(|c| c.to_string()));
                }
            }
            let mut word = String::new();
            let mut word_len = 0usize;
            for &c in &lowered {
                if is_cjk(c) || is_space(c) || !is_word(c) {
                    if word_len > 1 {
                        tokens.insert(std::mem::take(&mut word));
                    } else {
                        word.clear();
                    }
                    word_len = 0;
                } else {
                    word.push(c);
                    word_len += 1;
                }
            }
            if word_len > 1 {
                tokens.insert(word);
            }
            tokens
        }
        for text in [
            "",
            "a",
            "ab",
            "Hello WORLD-wide_42 test",
            "搜",
            "搜索",
            "搜索引擎",
            "搜索引擎引",
            "搜索引擎索引",
            "Rust 搜索引擎, a test!",
            "x搜y索z引",
            "naïve café — résumé 1234567890",
            "ＡＢＣ 全角 テストです",
        ] {
            assert_eq!(text_shingles(text), reference(text), "{text:?}");
        }
    }

    #[test]
    fn shingles_mix_words_and_cjk() {
        let s = text_shingles("Rust 搜索引擎, a test!");
        for expected in ["rust", "test", "搜索", "索引", "引擎", "搜"] {
            assert!(s.contains(expected), "{expected}");
        }
        assert!(!s.contains("a"));
    }

    #[test]
    fn groups_near_duplicates() {
        let texts = [
            "rust async runtime guide",
            "python packaging",
            "rust async runtime guide!",
        ];
        assert_eq!(group_indices(&texts, 0.45), vec![vec![0, 2], vec![1]]);
    }

    #[test]
    fn grouping_matches_hashset_jaccard_scan() {
        // Specification oracle: the retired implementation compared
        // HashSet<String> shingles with per-string hashing. The interned
        // fingerprint + length-ratio prefilter must decide identically.
        fn brute_jaccard(a: &HashSet<String>, b: &HashSet<String>) -> f64 {
            if a.is_empty() || b.is_empty() {
                return 0.0;
            }
            let (small, large) = if a.len() <= b.len() { (a, b) } else { (b, a) };
            let common = small.iter().filter(|s| large.contains(*s)).count();
            common as f64 / (a.len() + b.len() - common) as f64
        }
        let texts = [
            "rust async runtime guide",
            "搜索引擎 索引 引擎",
            "rust async runtime guide!",
            "",
            "rust",
            "搜索引擎",
            "alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu",
            "alpha beta gamma delta epsilon zeta eta theta",
        ];
        for threshold in [0.0, 0.45, 0.78, 1.0] {
            let shingles: Vec<HashSet<String>> = texts.iter().map(|t| text_shingles(t)).collect();
            let mut expected: Vec<Vec<usize>> = Vec::new();
            for (index, current) in shingles.iter().enumerate() {
                match expected
                    .iter_mut()
                    .find(|group| brute_jaccard(current, &shingles[group[0]]) >= threshold)
                {
                    Some(group) => group.push(index),
                    None => expected.push(vec![index]),
                }
            }
            assert_eq!(group_indices(&texts, threshold), expected, "{threshold}");
        }
    }

    #[test]
    fn full_content_mirrors() {
        let body = "alpha beta gamma delta epsilon zeta eta theta";
        let texts = [body, "", body, "other words here entirely"];
        assert_eq!(
            full_content_duplicates(&texts, 0.78),
            vec![None, None, Some(0), None]
        );
    }
}
