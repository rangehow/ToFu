//! `tofu_memory`: PyO3 bindings over the pure relevance kernels.
//!
//! Every binding mirrors a function in `lib/memory/relevance/`. The Python
//! module keeps its `_python_*` body as the oracle/fallback; these signatures
//! are what the wrapper prefers when the extension imports. `k1`/`b` and the
//! body character ceiling stay caller-supplied so the Python owner remains
//! the single authority for tuning constants and storage limits.

use pyo3::prelude::*;
use pyo3::types::{PyAny, PyDict, PyList, PyString};

use crate::score::{self, ScoreAccumulator, TokenCorpusIndex};
use crate::search::MemoryFields;
use crate::tokenize as tokenizer;

fn dict_item<'py>(dict: &Bound<'py, PyDict>, key: &str) -> PyResult<Option<Bound<'py, PyAny>>> {
    dict.get_item(key)
}

/// A missing key reads as `''`; a present non-string value cannot be ranked by
/// the native path, so the caller falls back to the Python oracle (which
/// raises the same TypeError the corpus always did).
fn text_field(dict: &Bound<'_, PyDict>, key: &str) -> PyResult<Option<String>> {
    match dict_item(dict, key)? {
        None => Ok(Some(String::new())),
        Some(value) => {
            if value.is_instance_of::<PyString>() {
                Ok(Some(value.extract::<String>()?))
            } else {
                Ok(None)
            }
        }
    }
}

fn tags_field(dict: &Bound<'_, PyDict>) -> PyResult<Option<Vec<String>>> {
    let Some(value) = dict_item(dict, "tags")? else {
        return Ok(Some(Vec::new()));
    };
    // The oracle ignores any non-list `tags` value entirely.
    if !value.is_instance_of::<PyList>() {
        return Ok(Some(Vec::new()));
    }
    let mut tags = Vec::with_capacity(value.len()?);
    for tag in value.try_iter()? {
        let tag = tag?;
        if !tag.is_instance_of::<PyString>() {
            return Ok(None);
        }
        tags.push(tag.extract::<String>()?);
    }
    Ok(Some(tags))
}

fn body_field(dict: &Bound<'_, PyDict>, include_body: bool) -> PyResult<Option<Option<String>>> {
    if !include_body {
        return Ok(Some(None));
    }
    let Some(value) = dict_item(dict, "body")? else {
        return Ok(Some(None));
    };
    if value.is_instance_of::<PyString>() {
        let body = value.extract::<String>()?;
        // `if body:` keeps an empty body out of the joined document.
        return Ok(Some(if body.is_empty() { None } else { Some(body) }));
    }
    if value.is_truthy()? {
        return Ok(None);
    }
    Ok(Some(None))
}

fn memory_fields(
    memory: &Bound<'_, PyAny>,
    include_body: bool,
) -> PyResult<Option<MemoryFields>> {
    let Some(dict) = memory.cast::<PyDict>().ok() else {
        return Ok(None);
    };
    let Some(name) = text_field(dict, "name")? else {
        return Ok(None);
    };
    let Some(description) = text_field(dict, "description")? else {
        return Ok(None);
    };
    let Some(trigger) = text_field(dict, "trigger")? else {
        return Ok(None);
    };
    let Some(tags) = tags_field(dict)? else {
        return Ok(None);
    };
    let Some(body) = body_field(dict, include_body)? else {
        return Ok(None);
    };
    Ok(Some(MemoryFields {
        name,
        description,
        trigger,
        tags,
        body,
    }))
}

/// `_cjk_tokens`.
#[pyfunction]
fn cjk_tokens(text: &str) -> Vec<String> {
    tokenizer::cjk_tokens(text)
}

/// `_tokenize`.
#[pyfunction]
fn tokenize(text: &str) -> Vec<String> {
    tokenizer::tokenize(text)
}

/// `_score_token_documents`: consumes the token-document iterable lazily and
/// retains only per-document query-term frequencies.
#[pyfunction]
fn score_token_documents(
    py: Python<'_>,
    query_tokens: Vec<String>,
    token_documents: &Bound<'_, PyAny>,
    k1: f64,
    b: f64,
) -> PyResult<Vec<(usize, f64)>> {
    let mut accumulator = ScoreAccumulator::from_query_tokens(&query_tokens);
    if accumulator.is_empty_query() {
        return Ok(Vec::new());
    }
    for document in token_documents.try_iter()? {
        let tokens = document?.extract::<Vec<String>>()?;
        accumulator.push(&tokens);
    }
    Ok(py.detach(|| accumulator.score(k1, b)))
}

/// `score_items`: tokenizes plain snippets and keeps only positive scores.
#[pyfunction]
fn score_items(
    py: Python<'_>,
    query_tokens: Vec<String>,
    items: Vec<String>,
    k1: f64,
    b: f64,
) -> PyResult<Vec<(usize, f64)>> {
    let mut scores = py.detach(|| {
        score::score_texts_for_query_tokens(&query_tokens, items.into_iter(), k1, b)
            .into_iter()
            .filter(|(_index, value)| *value > 0.0)
            .collect::<Vec<_>>()
    });
    py.detach(|| score::sort_ranked(&mut scores));
    Ok(scores)
}

/// `filter_relevant_memories` shortlist selection.
///
/// Returns `None` when the native path must not answer: the query has no
/// usable terms (the oracle returns the input unchanged) or a memory field is
/// not rankable (the oracle raises). The caller then runs `_python_*`.
#[pyfunction]
fn filter_relevant_memories(
    py: Python<'_>,
    memories: &Bound<'_, PyList>,
    query_tokens: Vec<String>,
    top_k: i64,
    k1: f64,
    b: f64,
) -> PyResult<Option<Vec<usize>>> {
    let mut accumulator = ScoreAccumulator::from_query_tokens(&query_tokens);
    if accumulator.is_empty_query() {
        return Ok(None);
    }
    for memory in memories.iter() {
        let Some(fields) = memory_fields(&memory, false)? else {
            return Ok(None);
        };
        accumulator.push(&tokenizer::tokenize(&fields.document_text(false, 0)));
    }
    Ok(Some(py.detach(|| {
        score::ranked_indices(accumulator.score(k1, b), top_k)
    })))
}

/// `_score_corpus`: body-inclusive BM25 ranking for the search entrypoints.
/// Returns `None` when a memory cannot be read natively.
#[pyfunction]
fn score_memories(
    py: Python<'_>,
    memories: &Bound<'_, PyList>,
    query_tokens: Vec<String>,
    include_body: bool,
    body_max_chars: usize,
    k1: f64,
    b: f64,
) -> PyResult<Option<Vec<(usize, f64)>>> {
    let mut accumulator = ScoreAccumulator::from_query_tokens(&query_tokens);
    if accumulator.is_empty_query() {
        return Ok(None);
    }
    for memory in memories.iter() {
        let Some(fields) = memory_fields(&memory, include_body)? else {
            return Ok(None);
        };
        accumulator.push(&tokenizer::tokenize(
            &fields.document_text(include_body, body_max_chars),
        ));
    }
    Ok(Some(py.detach(|| {
        let mut scores = accumulator.score(k1, b);
        score::sort_ranked(&mut scores);
        scores
    })))
}

/// The retained corpus object behind `TokenCorpusIndex`.
#[pyclass(module = "tofu_memory", name = "_TokenCorpusIndex")]
struct NativeTokenCorpusIndex {
    index: TokenCorpusIndex,
}

#[pymethods]
impl NativeTokenCorpusIndex {
    #[new]
    fn new(token_documents: &Bound<'_, PyAny>) -> PyResult<Self> {
        let mut index = TokenCorpusIndex::new();
        for document in token_documents.try_iter()? {
            let tokens = document?.extract::<Vec<String>>()?;
            index.push(&tokens);
        }
        Ok(Self { index })
    }

    fn score(
        &self,
        py: Python<'_>,
        query_tokens: Vec<String>,
        k1: f64,
        b: f64,
    ) -> Vec<(usize, f64)> {
        py.detach(|| self.index.score_tokens(&query_tokens, k1, b))
    }
}

#[pymodule]
fn tofu_memory(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_function(wrap_pyfunction!(cjk_tokens, module)?)?;
    module.add_function(wrap_pyfunction!(tokenize, module)?)?;
    module.add_function(wrap_pyfunction!(score_token_documents, module)?)?;
    module.add_function(wrap_pyfunction!(score_items, module)?)?;
    module.add_function(wrap_pyfunction!(filter_relevant_memories, module)?)?;
    module.add_function(wrap_pyfunction!(score_memories, module)?)?;
    module.add_class::<NativeTokenCorpusIndex>()?;
    Ok(())
}
