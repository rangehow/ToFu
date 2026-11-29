//! Shared Python-mapping helpers for the model-routing bindings.

use std::collections::BTreeSet;

use pyo3::prelude::*;
use pyo3::types::PyDict;

/// Python renders a falsy value as `""`, otherwise `str(value)`.
pub fn text_or_empty(value: Option<&Bound<'_, PyAny>>) -> PyResult<String> {
    match value {
        None => Ok(String::new()),
        Some(value) => {
            if !value.is_truthy()? {
                return Ok(String::new());
            }
            Ok(value.str()?.to_string_lossy().into_owned())
        }
    }
}

pub fn get_or_none<'py>(
    value: &Bound<'py, PyAny>,
    key: &str,
) -> PyResult<Option<Bound<'py, PyAny>>> {
    if let Ok(dict) = value.cast::<PyDict>() {
        dict.get_item(key)
    } else {
        let result = value.call_method1("get", (key,))?;
        if result.is_none() {
            Ok(None)
        } else {
            Ok(Some(result))
        }
    }
}

/// A falsy or absent mapping stands in for `value or {}`.
pub fn mapping_or_empty<'py>(
    py: Python<'py>,
    value: Option<Bound<'py, PyAny>>,
) -> PyResult<Bound<'py, PyAny>> {
    match value {
        Some(value) if value.is_truthy()? => Ok(value),
        _ => Ok(PyDict::new(py).into_any()),
    }
}

/// `grant_key(ref)` over a mapping's `creator_id` and `model_id`.
pub fn grant_key_of(value: &Bound<'_, PyAny>) -> PyResult<(String, String)> {
    let creator = text_or_empty(get_or_none(value, "creator_id")?.as_ref())?;
    let model = text_or_empty(get_or_none(value, "model_id")?.as_ref())?;
    Ok((creator, model))
}

/// One grant's `excluded_wire_model_ids` as exact Python `str` values.
pub fn exclusion_set(grant: &Bound<'_, PyAny>) -> PyResult<BTreeSet<String>> {
    let mut excluded = BTreeSet::new();
    let Some(values) = get_or_none(grant, "excluded_wire_model_ids")? else {
        return Ok(excluded);
    };
    if !values.is_truthy()? {
        return Ok(excluded);
    }
    for value in values.try_iter()? {
        excluded.insert(value?.str()?.to_string_lossy().into_owned());
    }
    Ok(excluded)
}

/// `grant_for` over one iterable of grants.
pub fn grant_for_in<'py>(
    grants: &Bound<'py, PyAny>,
    wanted: &(String, String),
) -> PyResult<Option<Bound<'py, PyAny>>> {
    for grant in grants.try_iter()? {
        let grant = grant?;
        if grant_key_of(&grant)? == *wanted {
            return Ok(Some(grant));
        }
    }
    Ok(None)
}
