//! Native relevance kernels for Tofu memory.
//!
//! Pure Rust, byte-compatible with the Python owner:
//! `lib/memory/relevance/_tokenize.py` (CJK bigram + Latin tokenizer),
//! `_score.py` (BM25 scoring pass and retained corpus index) and
//! `_search.py` (memory shortlist selection). The Python modules keep their
//! `_python_*` bodies as the oracle and fall back to them whenever this
//! extension is absent or a value cannot be represented natively.

#[cfg(feature = "python")]
pub mod python;
pub mod score;
pub mod search;
pub mod tokenize;
