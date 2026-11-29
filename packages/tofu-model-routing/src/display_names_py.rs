//! Python bindings for `lib/model_routing/display_names.py`.

use pyo3::prelude::*;

use crate::display_names as core;

#[pyfunction]
pub fn canonical_display_name(value: &str) -> String {
    core::canonical_display_name(value)
}

#[pyfunction]
pub fn resolve_display_name(model_id: &str, declared: Option<&str>, price: Option<&str>) -> String {
    core::resolve_display_name(model_id, declared, price)
}

#[pyfunction]
pub fn is_derived_display_name(name: &str, model_id: &str, price: Option<&str>) -> bool {
    core::is_derived_display_name(name, model_id, price)
}

#[pyfunction]
pub fn display_name_issues(name: &str, model_id: &str) -> Vec<String> {
    core::display_name_issues(name, model_id)
}
