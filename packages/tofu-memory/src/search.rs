//! Authoritative memory tokenization and Okapi BM25 ranking built on
//! [`tofu_harness_index`].
//!
//! Callers in `tofu-front-host` and memory routes reuse these primitives
//! instead of maintaining hand-rolled tokenizers or ad-hoc BM25 scorers.

use serde_json::Value;
use tofu_harness_index::{Bm25Index, IndexScope, MemKv, SearchFilter};

/// Tokenize text using the workspace's canonical Unicode NFKC + code-aware +
/// CJK unigram/bigram tokenizer (`tofu_harness_index::tokenize`).
pub fn memory_tokenize(text: &str) -> Vec<String> {
    tofu_harness_index::tokenize(text)
}

/// Rank `doc_texts` against `query_tokens` via [`tofu_harness_index::Bm25Index`].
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
    let Ok(scope) = IndexScope::from_prefix("memory_rank") else {
        return Vec::new();
    };
    let index = Bm25Index::new(scope);
    let mut kv = MemKv::new();
    for (idx, text) in doc_texts.iter().enumerate() {
        let doc_id = format!("{idx:012}");
        let _ = index.upsert_document_with_namespace(&mut kv, &doc_id, text, "", Value::Null, 0);
    }
    let hits = index
        .search_bm25(&kv, &query, &SearchFilter::default(), n)
        .unwrap_or_default();

    let mut scores = vec![0.0f64; n];
    for hit in hits {
        if let Ok(idx) = hit.doc_id.parse::<usize>() {
            if idx < n {
                scores[idx] = hit.score;
            }
        }
    }
    let mut ranked: Vec<(usize, f64)> = scores.into_iter().enumerate().collect();
    ranked.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.cmp(&b.0))
    });
    ranked
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn bm25_rank_handles_empty_inputs() {
        assert!(bm25_rank(&[], &["hello".to_owned()]).is_empty());
        assert!(bm25_rank(&["hello".to_owned()], &[]).is_empty());
    }
}
