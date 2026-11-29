//! Python bindings for `lib/model_routing/wire_grants.py`.

use std::collections::BTreeSet;

use pyo3::prelude::*;
use pyo3::types::{PyAny, PyDict, PySet};

use crate::py_support::{exclusion_set, get_or_none, grant_for_in, grant_key_of};
use crate::wire::allows_wire;

#[pyfunction]
pub fn grant_for<'py>(
    grants: &Bound<'py, PyAny>,
    reference: &Bound<'py, PyAny>,
) -> PyResult<Option<Bound<'py, PyAny>>> {
    let wanted = grant_key_of(reference)?;
    grant_for_in(grants, &wanted)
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
