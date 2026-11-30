//! BM25 scoring pass over tokenized documents.
//!
//! Mirrors `lib/memory/relevance/_score.py`: every source document gets a
//! score, the query terms are distinct tokens in first-occurrence order, and
//! the formula is the same `log((N - df + 0.5) / (df + 0.5) + 1)` IDF with
//! `k1`/`b` supplied by the Python owner so the constants keep one authority.

use std::collections::HashMap;

use crate::tokenize::tokenize;

/// A document's length and per-query-term frequencies, in query-term order.
struct DocumentStat {
    length: usize,
    term_frequency: Vec<u32>,
}

/// Incremental scorer: retains only each document's length and query-term
/// frequencies, so it never keeps the corpus token lists.
pub struct ScoreAccumulator {
    terms: Vec<String>,
    term_index: HashMap<String, usize>,
    document_stats: Vec<DocumentStat>,
    document_frequency: Vec<usize>,
    total_document_length: usize,
}

/// Query tokens in first-occurrence order (the same order both native paths
/// use, so streaming scores and a retained corpus index compare bit-for-bit).
fn distinct_terms(tokens: &[String]) -> Vec<String> {
    let mut index: HashMap<&str, ()> = HashMap::new();
    let mut terms = Vec::new();
    for token in tokens {
        if index.insert(token.as_str(), ()).is_none() {
            terms.push(token.clone());
        }
    }
    terms
}

impl ScoreAccumulator {
    pub fn from_query_tokens(query_tokens: &[String]) -> Self {
        let terms = distinct_terms(query_tokens);
        let mut term_index = HashMap::with_capacity(terms.len());
        for (index, term) in terms.iter().enumerate() {
            term_index.insert(term.clone(), index);
        }
        let document_frequency = vec![0; terms.len()];
        Self {
            terms,
            term_index,
            document_stats: Vec::new(),
            document_frequency,
            total_document_length: 0,
        }
    }

    pub fn new(query: &str) -> Self {
        Self::from_query_tokens(&tokenize(query))
    }

    pub fn is_empty_query(&self) -> bool {
        self.terms.is_empty()
    }

    pub fn push(&mut self, tokens: &[String]) {
        let mut term_frequency = vec![0u32; self.terms.len()];
        for token in tokens {
            if let Some(&term) = self.term_index.get(token.as_str()) {
                term_frequency[term] += 1;
            }
        }
        for (term, frequency) in term_frequency.iter().enumerate() {
            if *frequency > 0 {
                self.document_frequency[term] += 1;
            }
        }
        self.document_stats.push(DocumentStat {
            length: tokens.len(),
            term_frequency,
        });
        self.total_document_length += tokens.len();
    }

    pub fn score(&self, k1: f64, b: f64) -> Vec<(usize, f64)> {
        score_stats(
            &self.document_frequency,
            &self.document_stats,
            self.total_document_length,
            k1,
            b,
        )
    }
}

fn score_stats(
    document_frequency: &[usize],
    document_stats: &[DocumentStat],
    total_document_length: usize,
    k1: f64,
    b: f64,
) -> Vec<(usize, f64)> {
    let document_count = document_stats.len();
    if document_count == 0 {
        return Vec::new();
    }
    let average_document_length = total_document_length as f64 / document_count as f64;
    let mut scores = Vec::with_capacity(document_count);
    for (index, stat) in document_stats.iter().enumerate() {
        let mut score = 0.0;
        for (term, &frequency) in stat.term_frequency.iter().enumerate() {
            if frequency == 0 {
                continue;
            }
            let frequency = frequency as f64;
            let frequency_in_documents = document_frequency[term];
            let inverse_document_frequency = ((document_count as f64
                - frequency_in_documents as f64
                + 0.5)
                / (frequency_in_documents as f64 + 0.5)
                + 1.0)
                .ln();
            let numerator = frequency * (k1 + 1.0);
            let denominator =
                frequency + k1 * (1.0 - b + b * stat.length as f64 / average_document_length);
            score += inverse_document_frequency * numerator / denominator;
        }
        scores.push((index, score));
    }
    scores
}

/// Source-ordered BM25 scores for a lazily consumed token-document stream.
pub fn score_token_documents<I>(
    query_tokens: &[String],
    token_documents: I,
    k1: f64,
    b: f64,
) -> Vec<(usize, f64)>
where
    I: Iterator<Item = Vec<String>>,
{
    let mut accumulator = ScoreAccumulator::from_query_tokens(query_tokens);
    if accumulator.is_empty_query() {
        return Vec::new();
    }
    for tokens in token_documents {
        accumulator.push(&tokens);
    }
    accumulator.score(k1, b)
}

/// Source-ordered BM25 scores for raw texts, tokenized in this pass, using
/// query tokens the Python tokenizer already produced (so a query the Rust
/// string bridge cannot carry still scores through the Python oracle).
pub fn score_texts_for_query_tokens<I>(
    query_tokens: &[String],
    texts: I,
    k1: f64,
    b: f64,
) -> Vec<(usize, f64)>
where
    I: Iterator<Item = String>,
{
    score_token_documents(
        query_tokens,
        texts.map(|text| tokenize(&text)),
        k1,
        b,
    )
}

/// `sorted(scores, key=lambda row: (-row.score, row.index))`, best first.
pub fn sort_ranked(scores: &mut [(usize, f64)]) {
    scores.sort_by(|left, right| {
        right
            .1
            .total_cmp(&left.1)
            .then_with(|| left.0.cmp(&right.0))
    });
}

/// Python `scores[:top_k]` index projection (`top_k` may be negative).
pub fn ranked_indices(mut scores: Vec<(usize, f64)>, top_k: i64) -> Vec<usize> {
    sort_ranked(&mut scores);
    let count = scores.len() as i64;
    let take = if top_k < 0 {
        (count + top_k).max(0)
    } else {
        top_k.min(count)
    } as usize;
    scores
        .into_iter()
        .take(take)
        .map(|(index, _score)| index)
        .collect()
}

/// Per-document term counts retained by `TokenCorpusIndex`.
pub struct TokenCorpusIndex {
    document_lengths: Vec<usize>,
    term_counts: Vec<Vec<(u32, u32)>>,
    vocabulary: HashMap<String, u32>,
    total_document_length: usize,
}

impl Default for TokenCorpusIndex {
    fn default() -> Self {
        Self::new()
    }
}

impl TokenCorpusIndex {
    pub fn new() -> Self {
        Self {
            document_lengths: Vec::new(),
            term_counts: Vec::new(),
            vocabulary: HashMap::new(),
            total_document_length: 0,
        }
    }

    pub fn push(&mut self, tokens: &[String]) {
        let mut counts: HashMap<u32, u32> = HashMap::new();
        for token in tokens {
            let next_id = self.vocabulary.len() as u32;
            let term_id = *self.vocabulary.entry(token.clone()).or_insert(next_id);
            *counts.entry(term_id).or_insert(0) += 1;
        }
        let mut entries: Vec<(u32, u32)> = counts.into_iter().collect();
        entries.sort_unstable_by_key(|(term_id, _count)| *term_id);
        self.document_lengths.push(tokens.len());
        self.term_counts.push(entries);
        self.total_document_length += tokens.len();
    }

    pub fn score(&self, query: &str, k1: f64, b: f64) -> Vec<(usize, f64)> {
        self.score_tokens(&tokenize(query), k1, b)
    }

    pub fn score_tokens(&self, query_tokens: &[String], k1: f64, b: f64) -> Vec<(usize, f64)> {
        if query_tokens.is_empty() {
            return Vec::new();
        }
        let terms = distinct_terms(query_tokens);
        let term_ids: Vec<Option<u32>> = terms
            .iter()
            .map(|term| self.vocabulary.get(term).copied())
            .collect();
        let mut document_frequency = vec![0; terms.len()];
        let mut document_stats = Vec::with_capacity(self.document_lengths.len());
        for (index, counts) in self.term_counts.iter().enumerate() {
            let mut term_frequency = vec![0u32; terms.len()];
            for (term, term_id) in term_ids.iter().enumerate() {
                let Some(term_id) = term_id else { continue };
                if let Ok(found) = counts.binary_search_by_key(term_id, |(id, _)| *id) {
                    term_frequency[term] = counts[found].1;
                    document_frequency[term] += 1;
                }
            }
            document_stats.push(DocumentStat {
                length: self.document_lengths[index],
                term_frequency,
            });
        }
        score_stats(
            &document_frequency,
            &document_stats,
            self.total_document_length,
            k1,
            b,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_query_keeps_no_scores() {
        assert!(
            score_token_documents(
                &tokenize("the and"),
                std::iter::empty::<Vec<String>>(),
                1.5,
                0.75
            )
            .is_empty()
        );
    }

    #[test]
    fn every_document_is_scored_including_zero_scores() {
        let documents = vec![
            vec!["needle".to_string()],
            vec!["haystack".to_string()],
        ];
        let scores = score_token_documents(
            &["needle".to_string()],
            documents.into_iter(),
            1.5,
            0.75,
        );
        assert_eq!(scores.len(), 2);
        assert_eq!(scores[0].0, 0);
        assert!(scores[0].1 > 0.0);
        assert_eq!(scores[1], (1, 0.0));
    }

    #[test]
    fn index_and_streaming_share_one_scoring_pass() {
        let documents = [
            "memory lock convoy".to_string(),
            "flask migration storage".to_string(),
            "memory memory".to_string(),
        ];
        let tokens: Vec<Vec<String>> = documents
            .iter()
            .map(|document| tokenize(document))
            .collect();
        let mut index = TokenCorpusIndex::new();
        for document in &tokens {
            index.push(document);
        }
        let streamed = score_token_documents(
            &tokenize("memory lock"),
            tokens.into_iter(),
            1.5,
            0.75,
        );
        assert_eq!(index.score("memory lock", 1.5, 0.75), streamed);
    }
}
