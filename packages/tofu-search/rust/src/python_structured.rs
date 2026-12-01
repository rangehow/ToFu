//! `tofu_search._native` bindings for structured API parsers, RSS/Atom feeds,
//! public reader formatters, and BYOK search provider protocols.

use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::types::PyDict;

use crate::{providers_api, structured};

#[pyfunction]
fn reconstruct_openalex_abstract(py: Python<'_>, json_text: &str) -> String {
    let owned = json_text.to_string();
    py.detach(|| structured::reconstruct_openalex_abstract(&owned))
}

#[pyfunction]
fn format_openalex_work(py: Python<'_>, json_text: &str) -> Option<String> {
    let owned = json_text.to_string();
    py.detach(|| structured::format_openalex_work(&owned))
}

#[pyfunction]
#[pyo3(signature = (json_text, max_results = 15))]
fn parse_openalex_works(
    py: Python<'_>,
    json_text: &str,
    max_results: usize,
) -> PyResult<Vec<Py<PyDict>>> {
    let owned = json_text.to_string();
    let works = py.detach(|| structured::parse_openalex_works(&owned, max_results));
    let mut out = Vec::with_capacity(works.len());
    for w in works {
        let d = PyDict::new(py);
        d.set_item("id", w.id)?;
        d.set_item("title", w.title)?;
        d.set_item("year", w.year)?;
        d.set_item("citations", w.citations)?;
        d.set_item("doi", w.doi)?;
        d.set_item("arxiv_id", w.arxiv_id)?;
        d.set_item("url", w.url)?;
        d.set_item("pdf_url", w.pdf_url)?;
        d.set_item("authors", w.authors)?;
        d.set_item("venue", w.venue)?;
        d.set_item("abstract_text", w.abstract_text)?;
        out.push(d.unbind());
    }
    Ok(out)
}

#[pyfunction]
#[pyo3(signature = (xml_text, default_source = "RSS", max_results = 10))]
fn parse_rss_feed(
    py: Python<'_>,
    xml_text: &str,
    default_source: &str,
    max_results: usize,
) -> PyResult<Vec<Py<PyDict>>> {
    let xml = xml_text.to_string();
    let src = default_source.to_string();
    let rows = py.detach(|| structured::parse_rss_feed(&xml, &src, max_results));
    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        let d = PyDict::new(py);
        d.set_item("title", r.title)?;
        d.set_item("snippet", r.snippet)?;
        d.set_item("url", r.url)?;
        d.set_item("source", r.source)?;
        if !r.published_date.is_empty() {
            d.set_item("published_date", r.published_date)?;
        }
        out.push(d.unbind());
    }
    Ok(out)
}

#[pyfunction]
fn html_fragment_to_text(py: Python<'_>, html: &str) -> String {
    let owned = html.to_string();
    py.detach(|| structured::html_fragment_to_text(&owned))
}

#[pyfunction]
#[pyo3(signature = (json_text, url = ""))]
fn format_wikipedia_extract(py: Python<'_>, json_text: &str, url: &str) -> Option<String> {
    let json = json_text.to_string();
    let u = url.to_string();
    py.detach(|| structured::format_wikipedia_extract(&json, &u))
}

#[pyfunction]
#[pyo3(signature = (question_json, answers_json = ""))]
fn format_stackexchange_qa(
    py: Python<'_>,
    question_json: &str,
    answers_json: &str,
) -> Option<String> {
    let q = question_json.to_string();
    let a = answers_json.to_string();
    py.detach(|| structured::format_stackexchange_qa(&q, &a))
}

#[pyfunction]
#[pyo3(signature = (item_json, comments_json = vec![]))]
fn format_hn_thread(
    py: Python<'_>,
    item_json: &str,
    comments_json: Vec<String>,
) -> Option<String> {
    let item = item_json.to_string();
    py.detach(|| structured::format_hn_thread(&item, &comments_json))
}

#[pyfunction]
#[pyo3(signature = (item_json, comments_json = "", kind = "issue"))]
fn format_github_item(
    py: Python<'_>,
    item_json: &str,
    comments_json: &str,
    kind: &str,
) -> Option<String> {
    let item = item_json.to_string();
    let comments = comments_json.to_string();
    let k = kind.to_string();
    py.detach(|| structured::format_github_item(&item, &comments, &k))
}

#[pyfunction]
#[pyo3(signature = (provider, query, max_results = 6, freshness = "", full_content = false, api_key = ""))]
fn build_provider_request(
    py: Python<'_>,
    provider: &str,
    query: &str,
    max_results: usize,
    freshness: &str,
    full_content: bool,
    api_key: &str,
) -> PyResult<Py<PyDict>> {
    let prov = provider.to_string();
    let q = query.to_string();
    let fresh = freshness.to_string();
    let key = api_key.to_string();
    let req = py
        .detach(|| {
            providers_api::build_provider_request(
                &prov,
                &q,
                max_results,
                &fresh,
                full_content,
                &key,
            )
        })
        .map_err(PyValueError::new_err)?;
    let d = PyDict::new(py);
    d.set_item("method", req.method)?;
    d.set_item("url", req.url)?;
    let hdrs = PyDict::new(py);
    for (k, v) in req.headers {
        hdrs.set_item(k, v)?;
    }
    d.set_item("headers", hdrs)?;
    let params = PyDict::new(py);
    for (k, v) in req.params {
        params.set_item(k, v)?;
    }
    d.set_item("params", params)?;
    d.set_item("body_json", req.body_json)?;
    Ok(d.unbind())
}

#[pyfunction]
#[pyo3(signature = (provider, body_json, max_results = 6))]
fn parse_provider_response(
    py: Python<'_>,
    provider: &str,
    body_json: &str,
    max_results: usize,
) -> PyResult<Vec<Py<PyDict>>> {
    let prov = provider.to_string();
    let body = body_json.to_string();
    let rows = py
        .detach(|| providers_api::parse_provider_response(&prov, &body, max_results))
        .map_err(PyValueError::new_err)?;
    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        let d = PyDict::new(py);
        d.set_item("title", r.title)?;
        d.set_item("snippet", r.snippet)?;
        d.set_item("url", r.url)?;
        d.set_item("source", r.source)?;
        if !r.full_content.is_empty() {
            d.set_item("full_content", r.full_content)?;
        }
        if !r.published_date.is_empty() {
            d.set_item("published_date", r.published_date)?;
        }
        out.push(d.unbind());
    }
    Ok(out)
}

pub fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_function(wrap_pyfunction!(reconstruct_openalex_abstract, module)?)?;
    module.add_function(wrap_pyfunction!(format_openalex_work, module)?)?;
    module.add_function(wrap_pyfunction!(parse_openalex_works, module)?)?;
    module.add_function(wrap_pyfunction!(parse_rss_feed, module)?)?;
    module.add_function(wrap_pyfunction!(html_fragment_to_text, module)?)?;
    module.add_function(wrap_pyfunction!(format_wikipedia_extract, module)?)?;
    module.add_function(wrap_pyfunction!(format_stackexchange_qa, module)?)?;
    module.add_function(wrap_pyfunction!(format_hn_thread, module)?)?;
    module.add_function(wrap_pyfunction!(format_github_item, module)?)?;
    module.add_function(wrap_pyfunction!(build_provider_request, module)?)?;
    module.add_function(wrap_pyfunction!(parse_provider_response, module)?)?;
    Ok(())
}
