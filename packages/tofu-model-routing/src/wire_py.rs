//! Python bindings for `lib/model_routing/wire_grants.py`.

use std::collections::BTreeSet;

use pyo3::prelude::*;
use pyo3::types::{PyAny, PyDict, PySet};

use crate::wire::allows_wire;

/// Python renders a falsy value as `""`, otherwise `str(value)`.
fn text_or_empty(value: Option<&Bound<'_, PyAny>>) -> PyResult<String> {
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

fn get_or_none<'py>(value: &Bound<'py, PyAny>, key: &str) -> PyResult<Option<Bound<'py, PyAny>>> {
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

/// `grant_key(ref)` over a mapping's `creator_id` and `model_id`.
fn grant_key_of(value: &Bound<'_, PyAny>) -> PyResult<(String, String)> {
    let creator = text_or_empty(get_or_none(value, "creator_id")?.as_ref())?;
    let model = text_or_empty(get_or_none(value, "model_id")?.as_ref())?;
    Ok((creator, model))
}

/// One credential's `excluded_wire_model_ids` as exact Python `str` values.
fn exclusion_set(grant: &Bound<'_, PyAny>) -> PyResult<BTreeSet<String>> {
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

#[pyfunction]
pub fn grant_for<'py>(
    grants: &Bound<'py, PyAny>,
    reference: &Bound<'py, PyAny>,
) -> PyResult<Option<Bound<'py, PyAny>>> {
    let wanted = grant_key_of(reference)?;
    for grant in grants.try_iter()? {
        let grant = grant?;
        if grant_key_of(&grant)? == wanted {
            return Ok(Some(grant));
        }
    }
    Ok(None)
}

#[pyfunction]
pub fn grant_allows_wire(grant: Option<&Bound<'_, PyAny>>, wire_model_id: &str) -> PyResult<bool> {
    let Some(grant) = grant else {
        return Ok(false);
    };
    Ok(allows_wire(&exclusion_set(grant)?, wire_model_id))
}

#[pyfunction]
pub fn grant_exclusions_by_model<'py>(
    py: Python<'py>,
    credentials: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyDict>> {
    // Vec keeps Python's first-seen key order instead of sorting keys.
    let mut merged: Vec<((String, String), BTreeSet<String>)> = Vec::new();
    for credential in credentials.try_iter()? {
        let credential = credential?;
        let Some(authorization) = get_or_none(&credential, "authorization")? else {
            continue;
        };
        if !authorization.is_truthy()? {
            continue;
        }
        let Some(grants) = get_or_none(&authorization, "models")? else {
            continue;
        };
        if !grants.is_truthy()? {
            continue;
        }
        for grant in grants.try_iter()? {
            let grant = grant?;
            let key = grant_key_of(&grant)?;
            let excluded = exclusion_set(&grant)?;
            if let Some((_, values)) = merged.iter_mut().find(|(existing, _)| *existing == key) {
                values.extend(excluded);
            } else {
                merged.push((key, excluded));
            }
        }
    }
    let out = PyDict::new(py);
    for ((creator, model), excluded) in merged {
        let values = PySet::empty(py)?;
        for wire in excluded {
            values.add(wire)?;
        }
        out.set_item((creator, model), values)?;
    }
    Ok(out)
}
