//! Port of the lexical BM25 scorer inside `rerank._rank_candidates`.
//!
//! Python keeps priors, fusion and diversification. Query terms arrive in the
//! caller's iteration order so the floating-point sum is bit-identical.

use rustc_hash::FxHashMap as HashMap;

use crate::lexical::visit_tokens;

/// `rerank.BM25_K1`.
pub const BM25_K1: f64 = 1.5;
/// `rerank.BM25_B`.
pub const BM25_B: f64 = 0.75;

/// BM25 score of each document text for the given (unique) query terms.
pub fn bm25_scores(query_terms: &[String], doc_texts: &[String]) -> Vec<f64> {
    let n = doc_texts.len();
    let q = query_terms.len();
    if n == 0 || q == 0 {
        return vec![0.0; n];
    }
    let mut min_q_len = usize::MAX;
    let mut max_q_len = 0usize;
    let mut first_byte_mask = [0u64; 4];
    for t in query_terms {
        let b = t.as_bytes();
        min_q_len = min_q_len.min(b.len());
        max_q_len = max_q_len.max(b.len());
        if let Some(&first) = b.first() {
            first_byte_mask[(first >> 6) as usize] |= 1u64 << (first & 63);
        }
    }
    let index: HashMap<&str, usize> = query_terms
        .iter()
        .enumerate()
        .map(|(i, t)| (t.as_str(), i))
        .collect();
    let mut tf_flat = vec![0usize; n * q];
    let mut df = vec![0usize; q];
    let mut doc_lens: Vec<usize> = Vec::with_capacity(n);
    let mut total_dl = 0usize;

    for (doc_idx, text) in doc_texts.iter().enumerate() {
        let row = &mut tf_flat[doc_idx * q..(doc_idx + 1) * q];
        let mut dl = 0usize;
        visit_tokens(text, |token| {
            dl += 1;
            let len = token.len();
            if len >= min_q_len && len <= max_q_len {
                let first = token.as_bytes()[0];
                if (first_byte_mask[(first >> 6) as usize] & (1u64 << (first & 63))) != 0 {
                    if let Some(&i) = index.get(token) {
                        row[i] += 1;
                    }
                }
            }
        });
        for (i, &count) in row.iter().enumerate() {
            if count > 0 {
                df[i] += 1;
            }
        }
        doc_lens.push(dl);
        total_dl += dl;
    }

    let avg_dl = total_dl as f64 / n as f64;
    let idf: Vec<f64> = df
        .iter()
        .map(|&d| {
            let d = d as f64;
            ((n as f64 - d + 0.5) / (d + 0.5) + 1.0).ln()
        })
        .collect();

    let mut scores = Vec::with_capacity(n);
    for (doc_idx, &dl) in doc_lens.iter().enumerate() {
        let row = &tf_flat[doc_idx * q..(doc_idx + 1) * q];
        let mut score = 0.0;
        let dl_norm = BM25_K1 * (1.0 - BM25_B + BM25_B * dl as f64 / avg_dl);
        for (i, &count) in row.iter().enumerate() {
            if count == 0 {
                continue;
            }
            let count = count as f64;
            let numerator = count * (BM25_K1 + 1.0);
            let denominator = count + dl_norm;
            score += idf[i] * numerator / denominator;
        }
        scores.push(score);
    }
    scores
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matching_document_scores_higher() {
        let terms = vec!["rust".to_owned(), "async".to_owned()];
        let docs = vec![
            "rust async runtime".to_owned(),
            "python".to_owned(),
            String::new(),
        ];
        let scores = bm25_scores(&terms, &docs);
        assert!(scores[0] > 0.0);
        assert_eq!(scores[1], 0.0);
        assert_eq!(scores[2], 0.0);
    }

    #[test]
    #[ignore = "perf benchmark"]
    fn bench_bm25_scores_200x8kb() {
        use std::time::Instant;

        let terms: Vec<String> = [
            "rust",
            "async",
            "sqlite",
            "postgres",
            "bm25",
            "tokenizer",
            "c++",
            "中文",
        ]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
        let docs: Vec<String> = (0..200usize)
            .map(|i| {
                let extra = if i % 3 == 0 {
                    "rust async sqlite C++ O(n log n) 中文搜索 "
                } else if i % 3 == 1 {
                    "postgres bm25 tokenizer lexical ranking "
                } else {
                    "general software engineering documentation text "
                };
                let sentence = format!(
                    "Document {i} section notes: {extra}with standard prose and identifiers var_{i} fn_{}. ",
                    i % 31
                );
                sentence.repeat(8200 / sentence.len() + 1)
            })
            .collect();

        let iters = 10usize;
        let start = Instant::now();
        let mut last = Vec::new();
        for _ in 0..iters {
            last = bm25_scores(&terms, &docs);
        }
        let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0 / iters as f64;
        let bits_xor: u64 = last.iter().fold(0u64, |acc, v| acc ^ v.to_bits());
        let sum: f64 = last.iter().sum();
        eprintln!(
            "[BENCH] tofu-search::bm25_scores (200 docs x ~8KB, 8 terms): {:.3} ms/call (sum={:.9}, xor={:016x})",
            elapsed_ms, sum, bits_xor
        );
    }
}
