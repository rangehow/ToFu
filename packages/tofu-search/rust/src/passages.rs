//! Port of `tofu_search/passages::select_relevant_passages`.
//!
//! Offsets are code-point indices into the link-free body, exactly as the
//! Python oracle slices `str`. Token sets are interned to ids so similarity
//! and coverage are sorted-vector merges instead of string hashing.

use std::cmp::Ordering;
use std::collections::BinaryHeap;

use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};

use crate::chars::is_space;
use crate::lexical::{query_subject, tokenize, visit_tokens};

const LINKS_HEADER: &str = "--- Page Links ---";
const GAP: &str = "\n\n[... omitted ...]\n\n";

fn gap_len() -> usize {
    GAP.chars().count()
}

type Span = (usize, usize);

#[inline]
fn char_at(text: &str, boc: &[usize], idx: usize) -> char {
    let b = text.as_bytes()[boc[idx]];
    if b < 0x80 {
        b as char
    } else {
        text[boc[idx]..boc[idx + 1]]
            .chars()
            .next()
            .expect("valid utf8 char")
    }
}

#[inline]
fn slice_chars<'a>(text: &'a str, boc: &[usize], start: usize, end: usize) -> &'a str {
    &text[boc[start]..boc[end]]
}

fn collapse_whitespace_str(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pending_space = false;
    for c in text.chars() {
        if is_space(c) {
            pending_space = !out.is_empty();
        } else {
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            out.push(c);
        }
    }
    out
}

fn merge_spans(spans: &[Span], text: &str, boc: &[usize]) -> Vec<Span> {
    let mut sorted = spans.to_vec();
    sorted.sort_unstable();
    let mut merged: Vec<Span> = Vec::with_capacity(sorted.len());
    for (start, end) in sorted {
        if let Some(last) = merged.last_mut() {
            let joins = start <= last.1
                || (start - last.1 <= 4
                    && slice_chars(text, boc, last.1, start)
                        .trim_matches(is_space)
                        .is_empty());
            if joins {
                last.1 = last.1.max(end);
                continue;
            }
        }
        merged.push((start, end));
    }
    merged
}

fn rendered_len(spans: &[Span], text: &str, boc: &[usize]) -> usize {
    let merged = merge_spans(spans, text, boc);
    let body: usize = merged.iter().map(|(s, e)| e - s).sum();
    body + gap_len() * merged.len().saturating_sub(1)
}

fn render_str(spans: &[Span], text: &str, boc: &[usize]) -> String {
    let merged = merge_spans(spans, text, boc);
    let mut out = String::new();
    for (index, (start, end)) in merged.into_iter().enumerate() {
        if index > 0 {
            out.push_str(GAP);
        }
        out.push_str(slice_chars(text, boc, start, end));
    }
    out
}

/// `re.finditer(r'\n\s*\n+', text)` spans in char offsets.
fn paragraph_gaps(text: &str, boc: &[usize]) -> Vec<Span> {
    let char_len = boc.len() - 1;
    let mut gaps = Vec::new();
    let mut index = 0;
    while index < char_len {
        if char_at(text, boc, index) != '\n' {
            index += 1;
            continue;
        }
        let mut run_end = index + 1;
        let mut last_nl = None;
        while run_end < char_len {
            let c = char_at(text, boc, run_end);
            if !is_space(c) {
                break;
            }
            if c == '\n' {
                last_nl = Some(run_end);
            }
            run_end += 1;
        }
        match last_nl {
            Some(nl_idx) => {
                let end = nl_idx + 1;
                gaps.push((index, end));
                index = end;
            }
            None => index += 1,
        }
    }
    gaps
}

fn chunk_spans(text: &str, boc: &[usize], chunk_chars: usize) -> Vec<Span> {
    let char_len = boc.len() - 1;
    let mut paragraphs = Vec::new();
    let mut start = 0;
    for (gap_start, gap_end) in paragraph_gaps(text, boc) {
        paragraphs.push((start, gap_start));
        start = gap_end;
    }
    paragraphs.push((start, char_len));
    let mut chunks = Vec::new();
    let mut current: Option<Span> = None;
    for (mut start, mut end) in paragraphs {
        while start < end && is_space(char_at(text, boc, start)) {
            start += 1;
        }
        while end > start && is_space(char_at(text, boc, end - 1)) {
            end -= 1;
        }
        if start == end {
            continue;
        }
        if end - start > chunk_chars {
            if let Some(span) = current.take() {
                chunks.push(span);
            }
            let step = chunk_chars - 120.min(chunk_chars / 8);
            let mut offset = start;
            while offset < end {
                chunks.push((offset, end.min(offset + chunk_chars)));
                if offset + chunk_chars >= end {
                    break;
                }
                offset += step;
            }
        } else if current.is_some_and(|span| end - span.0 <= chunk_chars) {
            current = current.map(|span| (span.0, end));
        } else {
            if let Some(span) = current.take() {
                chunks.push(span);
            }
            current = Some((start, end));
        }
    }
    if let Some(span) = current {
        chunks.push(span);
    }
    chunks
}

fn fallback_excerpt(
    text: &str,
    boc: &[usize],
    max_chars: usize,
    chunk_chars: usize,
    edges: bool,
) -> String {
    let char_len = boc.len() - 1;
    if !edges || max_chars < gap_len() + 2 {
        return slice_chars(text, boc, 0, max_chars.min(char_len))
            .trim_end_matches(is_space)
            .to_owned();
    }
    let edge = chunk_chars.max(80).min((max_chars - gap_len()) / 2);
    let spans = [(0, edge), (char_len - edge, char_len)];
    render_str(&spans, text, boc)
        .trim_end_matches(is_space)
        .to_owned()
}

/// Interned token ids; sets are sorted, deduplicated id vectors.
struct Interner(HashMap<String, u32>);

impl Interner {
    #[inline]
    fn get(&self, token: &str) -> Option<u32> {
        self.0.get(token).copied()
    }

    #[inline]
    fn id(&mut self, token: &str) -> u32 {
        if let Some(&existing) = self.0.get(token) {
            return existing;
        }
        let next = self.0.len() as u32;
        self.0.insert(token.to_owned(), next);
        next
    }

    fn set_from_text(&mut self, text: &str) -> Vec<u32> {
        let mut ids = Vec::new();
        visit_tokens(text, |tok| ids.push(self.id(tok)));
        ids.sort_unstable();
        ids.dedup();
        ids
    }
}

#[inline]
fn intersection_len(a: &[u32], b: &[u32]) -> usize {
    let (mut i, mut j, mut n) = (0, 0, 0);
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            Ordering::Less => i += 1,
            Ordering::Greater => j += 1,
            Ordering::Equal => {
                n += 1;
                i += 1;
                j += 1;
            }
        }
    }
    n
}

struct Candidate {
    idx: usize,
    score: f64,
    hits: Vec<u32>,
    terms: Vec<u32>,
    /// Cached maximum Jaccard similarity against `chosen_terms[0..checked_epoch]`.
    max_sim: f64,
    checked_epoch: usize,
}

/// Heap entry ordered like the oracle's `(-priority, idx)` min-heap tuple,
/// carrying `eval_epoch` for exact Minoux CELF lazy re-evaluation.
#[derive(Clone, Copy)]
struct Pending {
    neg_priority: f64,
    idx: usize,
    candidate: usize,
    eval_epoch: usize,
}

impl PartialEq for Pending {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}
impl Eq for Pending {}
impl PartialOrd for Pending {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Pending {
    fn cmp(&self, other: &Self) -> Ordering {
        // Reversed: BinaryHeap is a max-heap. Python compares -0.0 == 0.0.
        let key = self
            .neg_priority
            .partial_cmp(&other.neg_priority)
            .unwrap_or(Ordering::Equal);
        key.then(self.idx.cmp(&other.idx)).reverse()
    }
}

/// `select_relevant_passages`: pack diverse query evidence into `max_chars`.
pub fn select_relevant_passages(
    text: &str,
    query: &str,
    max_chars: i64,
    chunk_chars: i64,
    include_lead: bool,
    fallback_edges: bool,
) -> String {
    if text.is_empty() || max_chars <= 0 {
        return String::new();
    }
    let max_chars = max_chars as usize;
    let without_links = text.split(LINKS_HEADER).next().unwrap_or("");
    let body = without_links.trim_matches(is_space);
    let mut boc: Vec<usize> = Vec::with_capacity(body.len() + 1);
    for (byte_idx, _) in body.char_indices() {
        boc.push(byte_idx);
    }
    boc.push(body.len());
    let body_char_len = boc.len() - 1;
    if body_char_len <= max_chars {
        return body.to_owned();
    }

    let query_tokens = tokenize(&query_subject(query));
    if query_tokens.is_empty() {
        let chunk = chunk_chars.max(0) as usize;
        return fallback_excerpt(body, &boc, max_chars, chunk, fallback_edges);
    }

    // Intern query tokens first so query term IDs are densely packed in `0..num_query_terms`.
    let mut interner = Interner(HashMap::default());
    let phrase = query_tokens.join(" ");
    let phrase_has_space = phrase.contains(' ');
    for tok in &query_tokens {
        interner.id(tok);
    }
    let num_query_terms = interner.0.len();

    let chunk_chars = (chunk_chars.min((max_chars / 2) as i64)).max(80) as usize;
    let spans = chunk_spans(body, &boc, chunk_chars);
    let mut candidates: Vec<Candidate> = Vec::new();
    let mut seen: HashSet<String> = HashSet::default();
    let mut q_counts = vec![0usize; num_query_terms];
    let mut heading_seen = vec![false; num_query_terms];
    let mut joined_buf = String::new();

    for (idx, &(start, end)) in spans.iter().enumerate() {
        let chunk_text = slice_chars(body, &boc, start, end);
        if !seen.insert(collapse_whitespace_str(chunk_text)) {
            continue;
        }
        q_counts.fill(0);
        joined_buf.clear();
        let mut token_count = 0usize;
        let mut phrase_match = false;
        let mut terms: Vec<u32> = Vec::new();
        visit_tokens(chunk_text, |tok| {
            token_count += 1;
            if phrase_has_space {
                if !joined_buf.is_empty() {
                    joined_buf.push(' ');
                }
                joined_buf.push_str(tok);
            } else if !phrase_match && tok.contains(phrase.as_str()) {
                phrase_match = true;
            }
            let id = interner.id(tok);
            if (id as usize) < num_query_terms {
                q_counts[id as usize] += 1;
            }
            terms.push(id);
        });

        let mut hits: Vec<u32> = Vec::new();
        let mut density_sum = 0usize;
        for (q_idx, &cnt) in q_counts.iter().enumerate() {
            if cnt > 0 {
                hits.push(q_idx as u32);
                density_sum += cnt.min(3);
            }
        }
        if hits.is_empty() {
            continue;
        }
        if phrase_has_space {
            phrase_match = joined_buf.contains(phrase.as_str());
        }
        let coverage = hits.len() as f64 / num_query_terms as f64;
        let density = density_sum as f64 / token_count.max(1) as f64;
        let heading_hits = match chunk_text.find('\n') {
            None => hits.len(),
            Some(nl) => {
                heading_seen.fill(false);
                let mut h_count = 0usize;
                visit_tokens(&chunk_text[..nl], |tok| {
                    if let Some(id) = interner.get(tok) {
                        let slot = id as usize;
                        if slot < num_query_terms && !heading_seen[slot] {
                            heading_seen[slot] = true;
                            h_count += 1;
                        }
                    }
                });
                h_count
            }
        };
        let score = coverage * 8.0
            + density * 12.0
            + if phrase_match { 2.0 } else { 0.0 }
            + heading_hits as f64 * 0.25;
        terms.sort_unstable();
        terms.dedup();
        candidates.push(Candidate {
            idx,
            score,
            hits,
            terms,
            max_sim: 0.0,
            checked_epoch: 0,
        });
    }
    if candidates.is_empty() {
        return fallback_excerpt(body, &boc, max_chars, chunk_chars, fallback_edges);
    }

    let mut chosen: Vec<Span> = Vec::new();
    let mut covered = vec![false; num_query_terms];
    let mut covered_count = 0usize;
    let mut chosen_terms: Vec<Vec<u32>> = Vec::new();

    if include_lead && max_chars >= 3 {
        let lead_end = spans[0].1.min(max_chars / 3);
        chosen.push((0, lead_end));
        let lead_str = slice_chars(body, &boc, 0, lead_end);
        visit_tokens(lead_str, |tok| {
            if let Some(id) = interner.get(tok) {
                let slot = id as usize;
                if slot < num_query_terms && !covered[slot] {
                    covered[slot] = true;
                    covered_count += 1;
                }
            }
        });
    }

    // Minoux CELF lazy greedy: priority(c, epoch) is monotonically non-increasing in epoch
    // because max Jaccard similarity only increases and uncovered query hits only decrease.
    let inv_q_len = num_query_terms as f64;
    let mut pending: BinaryHeap<Pending> = candidates
        .iter()
        .enumerate()
        .map(|(candidate_idx, c)| {
            let new_hits = c.hits.iter().filter(|&&h| !covered[h as usize]).count();
            let priority = c.score + (6 * new_hits) as f64 / inv_q_len;
            Pending {
                neg_priority: -priority,
                idx: c.idx,
                candidate: candidate_idx,
                eval_epoch: 0,
            }
        })
        .collect();

    let gap = gap_len();
    let mut trial: Vec<Span> = Vec::new();
    while let Some(mut entry) = pending.pop() {
        let current_epoch = chosen_terms.len();
        if entry.eval_epoch < current_epoch {
            let cand = &mut candidates[entry.candidate];
            let mut max_sim = cand.max_sim;
            for previous in &chosen_terms[cand.checked_epoch..current_epoch] {
                let common = intersection_len(&cand.terms, previous);
                let union = cand.terms.len() + previous.len() - common;
                let sim = common as f64 / union.max(1) as f64;
                if sim > max_sim {
                    max_sim = sim;
                }
            }
            cand.max_sim = max_sim;
            cand.checked_epoch = current_epoch;
            let new_hits = cand.hits.iter().filter(|&&h| !covered[h as usize]).count();
            let priority = cand.score * (1.0 - 0.65 * max_sim) + (6 * new_hits) as f64 / inv_q_len;
            entry.neg_priority = -priority;
            entry.eval_epoch = current_epoch;
            if pending.peek().is_some_and(|top| *top > entry) {
                pending.push(entry);
                continue;
            }
        }

        let cand_idx = entry.candidate;
        let span_idx = candidates[cand_idx].idx;
        let (start, mut end) = spans[span_idx];
        trial.clear();
        trial.extend_from_slice(&chosen);
        trial.push((start, end));
        if rendered_len(&trial, body, &boc) <= max_chars {
            chosen.push((start, end));
            for &h in &candidates[cand_idx].hits {
                let slot = h as usize;
                if !covered[slot] {
                    covered[slot] = true;
                    covered_count += 1;
                }
            }
            chosen_terms.push(std::mem::take(&mut candidates[cand_idx].terms));
        } else {
            let used = rendered_len(&chosen, body, &boc) as i64;
            let separator = if chosen.is_empty() { 0 } else { gap as i64 };
            let remaining = max_chars as i64 - used - separator;
            let has_new = candidates[cand_idx]
                .hits
                .iter()
                .any(|&h| !covered[h as usize]);
            if remaining > 0 && (covered_count == 0 || has_new) {
                end = end.min(start + remaining as usize);
                chosen.push((start, end));
                let selected_str = slice_chars(body, &boc, start, end);
                let selected_terms = interner.set_from_text(selected_str);
                for &id in &selected_terms {
                    let slot = id as usize;
                    if slot < num_query_terms && !covered[slot] {
                        covered[slot] = true;
                        covered_count += 1;
                    }
                }
                chosen_terms.push(selected_terms);
            }
        }
        if max_chars as i64 - rendered_len(&chosen, body, &boc) as i64 <= gap as i64 {
            break;
        }
    }

    let rendered = render_str(&chosen, body, &boc);
    let truncated_end = rendered
        .char_indices()
        .nth(max_chars)
        .map_or(rendered.len(), |(b, _)| b);
    rendered[..truncated_end]
        .trim_end_matches(is_space)
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_body_is_returned_whole_without_links() {
        let text = "  hello world \n--- Page Links ---\n[1] x";
        assert_eq!(
            select_relevant_passages(text, "q", 100, 1200, false, false),
            "hello world"
        );
    }

    #[test]
    fn selects_query_evidence_with_gap_markers() {
        let filler = "lorem ipsum dolor sit amet. ".repeat(20);
        let text = format!("{filler}\n\nrust borrow checker explained\n\n{filler}\n\nmore rust lifetimes\n\n{filler}");
        let out = select_relevant_passages(&text, "rust lifetimes", 200, 1200, false, false);
        assert!(out.contains("rust borrow checker") || out.contains("rust lifetimes"));
        assert!(out.chars().count() <= 200);
    }

    #[test]
    fn no_query_terms_returns_lead() {
        let text = "a".repeat(50) + " " + &"b".repeat(50);
        assert_eq!(
            select_relevant_passages(&text, "the", 10, 1200, false, false),
            "a".repeat(10)
        );
    }

    #[test]
    fn celf_matches_exhaustive_greedy_bit_for_bit() {
        // Exhaustive greedy reference that rebuilds the entire priority heap on every step.
        fn reference_select_relevant_passages(
            text: &str,
            query: &str,
            max_chars: i64,
            chunk_chars: i64,
            include_lead: bool,
            fallback_edges: bool,
        ) -> String {
            if text.is_empty() || max_chars <= 0 {
                return String::new();
            }
            let max_chars = max_chars as usize;
            let without_links = text.split(LINKS_HEADER).next().unwrap_or("");
            let body = without_links.trim_matches(is_space);
            let mut boc: Vec<usize> = body.char_indices().map(|(b, _)| b).collect();
            boc.push(body.len());
            if boc.len() - 1 <= max_chars {
                return body.to_owned();
            }
            let query_tokens = tokenize(&query_subject(query));
            if query_tokens.is_empty() {
                return fallback_excerpt(
                    body,
                    &boc,
                    max_chars,
                    chunk_chars.max(0) as usize,
                    fallback_edges,
                );
            }
            let mut interner = Interner(HashMap::default());
            let phrase = query_tokens.join(" ");
            let mut query_terms: Vec<u32> = query_tokens.iter().map(|t| interner.id(t)).collect();
            query_terms.sort_unstable();
            query_terms.dedup();
            let chunk_chars = (chunk_chars.min((max_chars / 2) as i64)).max(80) as usize;
            let spans = chunk_spans(body, &boc, chunk_chars);
            let mut cands: Vec<(usize, f64, Vec<u32>, Vec<u32>)> = Vec::new();
            let mut seen: HashSet<String> = HashSet::default();
            for (idx, &(start, end)) in spans.iter().enumerate() {
                let chunk_text = slice_chars(body, &boc, start, end);
                if !seen.insert(collapse_whitespace_str(chunk_text)) {
                    continue;
                }
                let tokens = tokenize(chunk_text);
                let token_count = tokens.len();
                let phrase_match = tokens.join(" ").contains(&phrase);
                let mut counts: HashMap<u32, usize> = HashMap::default();
                for t in tokens {
                    *counts.entry(interner.id(&t)).or_insert(0) += 1;
                }
                let hits: Vec<u32> = query_terms
                    .iter()
                    .copied()
                    .filter(|t| counts.contains_key(t))
                    .collect();
                if hits.is_empty() {
                    continue;
                }
                let coverage = hits.len() as f64 / query_terms.len() as f64;
                let density_sum: usize = hits.iter().map(|t| counts[t].min(3)).sum();
                let density = density_sum as f64 / token_count.max(1) as f64;
                let heading = chunk_text.split('\n').next().unwrap_or("");
                let heading_set = interner.set_from_text(heading);
                let heading_hits = intersection_len(&query_terms, &heading_set);
                let score = coverage * 8.0
                    + density * 12.0
                    + if phrase_match { 2.0 } else { 0.0 }
                    + heading_hits as f64 * 0.25;
                let mut terms: Vec<u32> = counts.into_keys().collect();
                terms.sort_unstable();
                cands.push((idx, score, hits, terms));
            }
            if cands.is_empty() {
                return fallback_excerpt(body, &boc, max_chars, chunk_chars, fallback_edges);
            }
            let mut chosen: Vec<Span> = Vec::new();
            let mut covered: HashSet<u32> = HashSet::default();
            let mut chosen_terms: Vec<Vec<u32>> = Vec::new();
            if include_lead && max_chars >= 3 {
                let lead_end = spans[0].1.min(max_chars / 3);
                chosen.push((0, lead_end));
                let lead_terms = interner.set_from_text(slice_chars(body, &boc, 0, lead_end));
                for t in &query_terms {
                    if lead_terms.binary_search(t).is_ok() {
                        covered.insert(*t);
                    }
                }
            }
            let priority = |c: &(usize, f64, Vec<u32>, Vec<u32>),
                            covered: &HashSet<u32>,
                            chosen_terms: &[Vec<u32>]|
             -> f64 {
                let similarity = chosen_terms
                    .iter()
                    .map(|prev| {
                        let common = intersection_len(&c.3, prev);
                        let union = c.3.len() + prev.len() - common;
                        common as f64 / union.max(1) as f64
                    })
                    .fold(0.0f64, f64::max);
                let new_hits = c.2.iter().filter(|h| !covered.contains(h)).count();
                c.1 * (1.0 - 0.65 * similarity) + (6 * new_hits) as f64 / query_terms.len() as f64
            };
            let mut live: Vec<usize> = (0..cands.len()).collect();
            let gap = gap_len();
            while !live.is_empty() {
                let mut best_pos = 0usize;
                let mut best_key = (
                    -priority(&cands[live[0]], &covered, &chosen_terms),
                    cands[live[0]].0,
                );
                for (pos, &ci) in live.iter().enumerate().skip(1) {
                    let key = (-priority(&cands[ci], &covered, &chosen_terms), cands[ci].0);
                    let ord = key
                        .0
                        .partial_cmp(&best_key.0)
                        .unwrap_or(Ordering::Equal)
                        .then(key.1.cmp(&best_key.1));
                    if ord == Ordering::Less {
                        best_key = key;
                        best_pos = pos;
                    }
                }
                let ci = live.remove(best_pos);
                let (start, mut end) = spans[cands[ci].0];
                let mut trial = chosen.clone();
                trial.push((start, end));
                if rendered_len(&trial, body, &boc) <= max_chars {
                    chosen.push((start, end));
                    covered.extend(cands[ci].2.iter().copied());
                    chosen_terms.push(cands[ci].3.clone());
                } else {
                    let used = rendered_len(&chosen, body, &boc) as i64;
                    let sep = if chosen.is_empty() { 0 } else { gap as i64 };
                    let remaining = max_chars as i64 - used - sep;
                    let has_new = cands[ci].2.iter().any(|h| !covered.contains(h));
                    if remaining > 0 && (covered.is_empty() || has_new) {
                        end = end.min(start + remaining as usize);
                        chosen.push((start, end));
                        let sel_terms = interner.set_from_text(slice_chars(body, &boc, start, end));
                        for t in &query_terms {
                            if sel_terms.binary_search(t).is_ok() {
                                covered.insert(*t);
                            }
                        }
                        chosen_terms.push(sel_terms);
                    }
                }
                if max_chars as i64 - rendered_len(&chosen, body, &boc) as i64 <= gap as i64 {
                    break;
                }
            }
            let rendered = render_str(&chosen, body, &boc);
            let cut = rendered
                .char_indices()
                .nth(max_chars)
                .map_or(rendered.len(), |(b, _)| b);
            rendered[..cut].trim_end_matches(is_space).to_owned()
        }

        // Case 1: Heavy tie-breaking with identical scores/densities across many chunks.
        let mut tied_doc = String::new();
        for i in 0..40usize {
            tied_doc.push_str(&format!(
                "Heading {i}: rust sqlite\nExact same density rust sqlite note tag{i} extra{}.\n\n",
                i % 5
            ));
        }
        for (include_lead, max_chars, chunk_chars) in [
            (false, 450, 120),
            (true, 600, 140),
            (false, 1200, 200),
            (true, 260, 100),
        ] {
            let got = select_relevant_passages(
                &tied_doc,
                "rust sqlite",
                max_chars,
                chunk_chars,
                include_lead,
                true,
            );
            let expected = reference_select_relevant_passages(
                &tied_doc,
                "rust sqlite",
                max_chars,
                chunk_chars,
                include_lead,
                true,
            );
            assert_eq!(
                got, expected,
                "mismatch for lead={include_lead} max={max_chars}"
            );
        }

        // Case 2: Mixed CJK + technical notation (C++, O(n log n)) + partial last passage.
        let mut mixed = String::new();
        for i in 0..30usize {
            mixed.push_str(&format!(
                "章节 {i} C++ O(n log n)\n中文搜索索引与 rust async 性能分析 段落{i} detail_{}.\n\n",
                i % 4
            ));
        }
        let got_mixed =
            select_relevant_passages(&mixed, "C++ 中文搜索 rust async", 520, 160, true, true);
        let exp_mixed = reference_select_relevant_passages(
            &mixed,
            "C++ 中文搜索 rust async",
            520,
            160,
            true,
            true,
        );
        assert_eq!(got_mixed, exp_mixed);
    }

    #[test]
    #[ignore = "perf benchmark"]
    fn bench_select_relevant_passages_100kb() {
        use std::time::Instant;

        let mut doc = String::with_capacity(110_000);
        let topics = [
            "rust ownership borrow checker lifetime annotations zero cost abstractions",
            "async runtime tokio executor future polling waker pin projection",
            "sqlite wal journal checkpoint btree index query planner vacuum",
            "postgres wire protocol prepared statement transaction isolation mvcc",
            "bm25 lexical search tokenization cjk bigram inverse document frequency",
            "html parser sanitizer dom tree extraction readability links",
        ];
        for i in 0..180usize {
            let topic = topics[i % topics.len()];
            let overlap = topics[(i + 1) % topics.len()];
            doc.push_str(&format!(
                "Section {i}: {topic}\nThis paragraph #{i} discusses {topic} alongside {overlap} in detail. \
                 Engineers measuring {topic} observe that cache locality, reduced allocations, and exact lazy \
                 selection preserve identical output ordering across iterations #{i}. Additional context words \
                 alpha{i} beta{} gamma{} delta{} epsilon{} fill the passage realistically.\n\n",
                i % 13,
                i % 17,
                i % 23,
                i % 29
            ));
        }
        assert!(doc.len() >= 95_000, "doc len={}", doc.len());
        let query = "rust borrow checker async runtime sqlite wal bm25 lexical";

        let iters = 20usize;
        let start = Instant::now();
        let mut last = String::new();
        for _ in 0..iters {
            last = select_relevant_passages(&doc, query, 12_000, 600, true, true);
        }
        let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0 / iters as f64;
        // Stable FNV-1a 64-bit digest to verify bit-identical output before/after optimization.
        let mut hash: u64 = 0xcbf29ce484222325;
        for &b in last.as_bytes() {
            hash ^= b as u64;
            hash = hash.wrapping_mul(0x100000001b3);
        }
        eprintln!(
            "[BENCH] tofu-search::select_relevant_passages ({}B doc, 180 paras): {:.3} ms/call (out_chars={}, fnv64={:016x})",
            doc.len(),
            elapsed_ms,
            last.chars().count(),
            hash
        );
    }
}
