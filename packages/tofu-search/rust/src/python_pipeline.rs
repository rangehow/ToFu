//! `tofu_search._native` bindings for the Phase 5 pure-Rust search, planning,
//! fusion, formatting, quality, and vertical-parser pipeline.

use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;

use crate::{core, formatting, json_lite, query_plan, vertical_parsers};

/// Dispatch any pure-Rust pipeline operation by name using JSON strings,
/// releasing the GIL during execution.
#[pyfunction]
fn dispatch_pipeline_json(py: Python<'_>, op: &str, payload_json: &str) -> PyResult<String> {
    let op_owned = op.to_string();
    let body_owned = payload_json.to_string();
    let out = py
        .detach(|| {
            let val = json_lite::parse(&body_owned)?;
            let res = core::dispatch_op(&op_owned, &val)?;
            Ok::<String, String>(res.to_json_string())
        })
        .map_err(PyValueError::new_err)?;
    Ok(out)
}

/// ``quality.site_scopes`` returning ``[(excluded, scope), ...]``.
#[pyfunction]
fn site_scopes(py: Python<'_>, query: &str) -> Vec<(bool, String)> {
    let q = query.to_string();
    py.detach(|| {
        query_plan::site_scopes(&q)
            .into_iter()
            .map(|s| (s.excluded, s.scope))
            .collect()
    })
}

/// ``quality.matches_site_constraints`` over ``[(excluded, scope), ...]``.
#[pyfunction]
fn matches_site_constraints(py: Python<'_>, url: &str, scopes: Vec<(bool, String)>) -> bool {
    let u = url.to_string();
    let parsed: Vec<query_plan::SiteScope> = scopes
        .into_iter()
        .map(|(excluded, scope)| query_plan::SiteScope { excluded, scope })
        .collect();
    py.detach(|| query_plan::matches_site_constraints(&u, &parsed))
}

/// ``verify.citations._title_similarity``.
#[pyfunction]
fn title_similarity(py: Python<'_>, a: &str, b: &str) -> f64 {
    let a_owned = a.to_string();
    let b_owned = b.to_string();
    py.detach(|| formatting::title_similarity(&a_owned, &b_owned))
}

/// ``engines.bing._bing_decode_url``.
#[pyfunction]
fn decode_bing_redirect_url(py: Python<'_>, raw_url: &str) -> Option<String> {
    let owned = raw_url.to_string();
    py.detach(|| vertical_parsers::decode_bing_redirect_url(&owned))
}

/// ``engines.ddg._result_url``.
#[pyfunction]
fn unwrap_ddg_url(py: Python<'_>, raw_url: &str) -> Option<String> {
    let owned = raw_url.to_string();
    py.detach(|| vertical_parsers::unwrap_ddg_url(&owned))
}

pub fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_function(wrap_pyfunction!(dispatch_pipeline_json, module)?)?;
    module.add_function(wrap_pyfunction!(site_scopes, module)?)?;
    module.add_function(wrap_pyfunction!(matches_site_constraints, module)?)?;
    module.add_function(wrap_pyfunction!(title_similarity, module)?)?;
    module.add_function(wrap_pyfunction!(decode_bing_redirect_url, module)?)?;
    module.add_function(wrap_pyfunction!(unwrap_ddg_url, module)?)?;
    Ok(())
}
