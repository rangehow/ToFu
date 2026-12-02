//! `tofu_search._native` bindings for the pure rerank helpers.
//!
//! `diversify_by_*` return ranks into the caller's already-sorted `scored`
//! list; the Python module maps them back to result dicts. The entity kernel
//! reports `deferred` when a non-ASCII host needs Python's IDNA codec.

use pyo3::prelude::*;

use crate::rerank::{self, EntityOutcome};

/// ``rerank._build_doc_text`` for one row's stripped fields.
#[pyfunction]
#[pyo3(signature = (full_content, title, snippet, query))]
fn build_doc_text(
    py: Python<'_>,
    full_content: Option<String>,
    title: Option<String>,
    snippet: Option<String>,
    query: String,
) -> String {
    py.detach(|| {
        rerank::build_doc_text(
            full_content.as_deref(),
            title.as_deref(),
            snippet.as_deref(),
            &query,
        )
    })
}

/// ``rerank.build_scoring_texts``; rows are ``(full_content, title, snippet)``.
#[pyfunction]
fn build_scoring_texts(
    py: Python<'_>,
    query: String,
    rows: Vec<(Option<String>, Option<String>, Option<String>)>,
) -> Vec<String> {
    py.detach(|| rerank::build_scoring_texts(&query, &rows))
}

/// ``rerank._domain_key``.
#[pyfunction]
fn domain_key(py: Python<'_>, url: String) -> String {
    py.detach(|| rerank::domain_key(&url))
}

/// ``rerank._diversify_by_domain`` as selected ranks.
#[pyfunction]
fn diversify_by_domain(
    py: Python<'_>,
    query: Option<String>,
    scores: Vec<f64>,
    urls: Vec<String>,
    top_k: i64,
    max_per_domain: i64,
) -> Vec<usize> {
    let query = query.unwrap_or_default();
    py.detach(|| rerank::diversify_by_domain(&query, &scores, &urls, top_k, max_per_domain))
}

/// ``rerank._diversify_by_entity`` as ``(deferred, ranks or None)``.
#[pyfunction]
fn diversify_by_entity(
    py: Python<'_>,
    query: String,
    scores: Vec<f64>,
    urls: Vec<String>,
    top_k: i64,
) -> (bool, Option<Vec<usize>>) {
    match py.detach(|| rerank::diversify_by_entity(&query, &scores, &urls, top_k)) {
        EntityOutcome::Deferred => (true, None),
        EntityOutcome::NoDiversify => (false, None),
        EntityOutcome::Ranks(ranks) => (false, Some(ranks)),
    }
}

pub fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_function(wrap_pyfunction!(build_doc_text, module)?)?;
    module.add_function(wrap_pyfunction!(build_scoring_texts, module)?)?;
    module.add_function(wrap_pyfunction!(domain_key, module)?)?;
    module.add_function(wrap_pyfunction!(diversify_by_domain, module)?)?;
    module.add_function(wrap_pyfunction!(diversify_by_entity, module)?)?;
    Ok(())
}
