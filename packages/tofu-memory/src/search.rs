//! Authoritative memory tokenization and Okapi BM25 ranking built on
//! [`tofu_harness_index`].
//!
//! Callers in `tofu-front-host` and memory routes reuse these primitives
//! instead of maintaining hand-rolled tokenizers or ad-hoc BM25 scorers.

use std::collections::HashMap;

use tofu_harness_index::bm25::{BM25_B, BM25_K1};

/// Tokenize text using the workspace's canonical Unicode NFKC + code-aware +
/// CJK unigram/bigram tokenizer (`tofu_harness_index::tokenize`).
pub fn memory_tokenize(text: &str) -> Vec<String> {
    tofu_harness_index::tokenize(text)
}

/// Rank `doc_texts` against `query_tokens` via single-pass query-term-only
/// Okapi BM25 with exact score parity to [`tofu_harness_index::Bm25Index`],
/// avoiding ephemeral `MemKv` / posting-list / `DocMeta` construction.
///
/// Returns `(index, score)` sorted descending by score with ascending index
/// tie-breaking. Unmatched documents are appended with score `0.0` in original
/// index order so callers filtering by `score > 0.0` or inspecting full rank
/// tables observe deterministic ordering.
pub fn bm25_rank(query_tokens: &[String], doc_texts: &[String]) -> Vec<(usize, f64)> {
    let n = doc_texts.len();
    if n == 0 || query_tokens.is_empty() {
        return Vec::new();
    }
    let query = query_tokens.join(" ");
    let mut term_to_idx: HashMap<String, usize> = HashMap::new();
    let mut q_len = 0usize;
    for term in tofu_harness_index::tokenize(&query) {
        if let std::collections::hash_map::Entry::Vacant(slot) = term_to_idx.entry(term) {
            slot.insert(q_len);
            q_len += 1;
        }
    }
    if q_len == 0 {
        return (0..n).map(|idx| (idx, 0.0)).collect();
    }

    let mut df = vec![0u64; q_len];
    let mut scratch_tf = vec![0u32; q_len];
    let mut matched_terms: Vec<usize> = Vec::with_capacity(q_len);
    let mut tf_entries: Vec<(usize, u32)> = Vec::new();
    let mut matched_docs: Vec<(usize, u32, usize, usize)> = Vec::new();
    let mut total_tokens = 0u64;

    for (doc_idx, text) in doc_texts.iter().enumerate() {
        let tokens = tofu_harness_index::tokenize(text);
        let doc_len = tokens.len() as u32;
        total_tokens = total_tokens.saturating_add(u64::from(doc_len));
        if doc_len == 0 {
            continue;
        }
        for tok in &tokens {
            if let Some(&t_idx) = term_to_idx.get(tok.as_str()) {
                if scratch_tf[t_idx] == 0 {
                    matched_terms.push(t_idx);
                }
                scratch_tf[t_idx] = scratch_tf[t_idx].saturating_add(1);
            }
        }
        if !matched_terms.is_empty() {
            // Accumulate terms in canonical ascending `term_idx` order so
            // floating-point sums match `Bm25Index::search_bm25` bit-for-bit.
            matched_terms.sort_unstable();
            let start = tf_entries.len();
            for &t_idx in &matched_terms {
                df[t_idx] += 1;
                tf_entries.push((t_idx, scratch_tf[t_idx]));
                scratch_tf[t_idx] = 0;
            }
            let end = tf_entries.len();
            matched_terms.clear();
            matched_docs.push((doc_idx, doc_len, start, end));
        }
    }

    let mut scores = vec![0.0f64; n];
    if !matched_docs.is_empty() {
        let n_f = n as f64;
        let avgdl = if total_tokens == 0 {
            1.0
        } else {
            total_tokens as f64 / n_f
        };
        let idf: Vec<f64> = df
            .iter()
            .map(|&d| {
                if d == 0 {
                    0.0
                } else {
                    let df_f = d as f64;
                    let ratio = ((n_f - df_f + 0.5) / (df_f + 0.5)).max(0.0);
                    (1.0 + ratio).ln()
                }
            })
            .collect();
        for (doc_idx, doc_len, start, end) in matched_docs {
            let dl = f64::from(doc_len);
            let length_norm = BM25_K1 * (1.0 - BM25_B + BM25_B * (dl / avgdl));
            let mut score = 0.0f64;
            for &(t_idx, tf) in &tf_entries[start..end] {
                let tf_f = f64::from(tf);
                score += idf[t_idx] * (tf_f * (BM25_K1 + 1.0)) / (tf_f + length_norm);
            }
            scores[doc_idx] = score;
        }
    }

    let mut ranked: Vec<(usize, f64)> = scores.into_iter().enumerate().collect();
    ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    ranked
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use tofu_harness_index::{Bm25Index, IndexScope, MemKv, SearchFilter};

    fn reference_bm25_rank(query_tokens: &[String], doc_texts: &[String]) -> Vec<(usize, f64)> {
        let n = doc_texts.len();
        if n == 0 || query_tokens.is_empty() {
            return Vec::new();
        }
        let query = query_tokens.join(" ");
        let scope = IndexScope::from_prefix("memory_rank").unwrap();
        let index = Bm25Index::new(scope);
        let mut kv = MemKv::new();
        for (idx, text) in doc_texts.iter().enumerate() {
            let doc_id = format!("{idx:012}");
            index
                .upsert_document_with_namespace(&mut kv, &doc_id, text, "", Value::Null, 0)
                .unwrap();
        }
        let hits = index
            .search_bm25(&kv, &query, &SearchFilter::default(), n)
            .unwrap();
        let mut scores = vec![0.0f64; n];
        for hit in hits {
            if let Ok(idx) = hit.doc_id.parse::<usize>() {
                if idx < n {
                    scores[idx] = hit.score;
                }
            }
        }
        let mut ranked: Vec<(usize, f64)> = scores.into_iter().enumerate().collect();
        ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        ranked
    }

    #[test]
    fn memory_tokenize_handles_ascii_code_and_cjk() {
        let tokens = memory_tokenize("parseHttpResponse 向量检索");
        assert!(tokens.iter().any(|t| t == "parse"));
        assert!(tokens.iter().any(|t| t == "http"));
        assert!(tokens.iter().any(|t| t == "向量"));
        assert!(tokens.iter().any(|t| t == "检索"));
    }

    #[test]
    fn bm25_rank_orders_relevant_documents_first_with_stable_ties() {
        let docs = vec![
            "unrelated gardening notes".to_owned(),
            "rust cargo workspace offline lockfile verification".to_owned(),
            "rust workspace lockfile and cargo build".to_owned(),
            "rust".to_owned(),
        ];
        let query = memory_tokenize("cargo lockfile");
        let ranked = bm25_rank(&query, &docs);
        assert_eq!(ranked.len(), docs.len());
        assert!(ranked[0].1 > 0.0);
        assert!(ranked[1].1 > 0.0);
        assert!(matches!(ranked[0].0, 1 | 2));
        assert!(matches!(ranked[1].0, 1 | 2));
        assert_eq!(ranked[2].1, 0.0);
        assert_eq!(ranked[3].1, 0.0);
        assert!(ranked[2].0 < ranked[3].0);
    }

    #[test]
    fn bm25_rank_matches_bm25_index_bit_for_bit_across_ascii_code_cjk_and_edge_cases() {
        let docs = vec![
            String::new(),
            "parseHttpResponse cargo lockfile lockfile 向量检索".to_owned(),
            "cargo build workspace parse_http_response 向量".to_owned(),
            "unrelated notes about gardening".to_owned(),
            "cargo lockfile workspace build".to_owned(),
            "cargo lockfile workspace build".to_owned(),
        ];
        for raw_query in [
            "cargo lockfile",
            "parseHttpResponse 向量检索 cargo",
            "lockfile lockfile",
            "!!!",
            "missing_term",
        ] {
            let query = vec![raw_query.to_owned()];
            let actual = bm25_rank(&query, &docs);
            let expected = reference_bm25_rank(&query, &docs);
            assert_eq!(actual.len(), expected.len(), "query={raw_query}");
            for ((ai, ascore), (ei, escore)) in actual.iter().zip(expected.iter()) {
                assert_eq!(ai, ei, "rank index mismatch for query={raw_query}");
                assert_eq!(
                    ascore.to_bits(),
                    escore.to_bits(),
                    "score mismatch for query={raw_query}: actual={ascore} expected={escore}"
                );
            }
        }
    }

    #[test]
    fn bm25_rank_handles_empty_inputs() {
        assert!(bm25_rank(&[], &["hello".to_owned()]).is_empty());
        assert!(bm25_rank(&["hello".to_owned()], &[]).is_empty());
    }
}
