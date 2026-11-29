//! Python bindings for `lib/model_routing/offering_metadata.py`.

use pyo3::prelude::*;
use pyo3::types::{PyAny, PyBool, PyDict, PyInt, PyList};

use crate::offering::normalize_field_names;

fn invalid_fields() -> PyErr {
    pyo3::exceptions::PyValueError::new_err("invalid inherited Model fields")
}

#[pyfunction]
pub fn declared_context_window<'py>(
    row: &Bound<'py, PyAny>,
) -> PyResult<Option<Bound<'py, PyAny>>> {
    let dict = row.cast::<PyDict>()?;
    for field in ["context_window", "context_length"] {
        let Some(value) = dict.get_item(field)? else {
            continue;
        };
        if value.is_instance_of::<PyBool>() || !value.is_instance_of::<PyInt>() {
            continue;
        }
        if value.gt(0)? {
            return Ok(Some(value));
        }
    }
    Ok(None)
}

#[pyfunction]
pub fn inherited_model_fields(offering: &Bound<'_, PyAny>) -> PyResult<Vec<String>> {
    let dict = offering.cast::<PyDict>()?;
    let Some(fields) = dict.get_item("inherited_model_fields")? else {
        return Ok(Vec::new());
    };
    let list = fields.cast::<PyList>().map_err(|_| invalid_fields())?;
    let mut names = Vec::with_capacity(list.len());
    for field in list.iter() {
        let name = field.extract::<String>().map_err(|_| invalid_fields())?;
        names.push(name);
    }
    normalize_field_names(&names).map_err(|_| invalid_fields())
}
