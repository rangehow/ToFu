//! Python bindings for `lib/model_routing/authorization_diff.py` cell
//! derivation. The proposed-authorization fold stays in Python because it
//! returns `ProposedAuthorization` dataclasses.

use pyo3::prelude::*;
use pyo3::types::{PyAny, PyDict, PyList};

use crate::py_support::{
    exclusion_set, get_or_none, grant_key_of, mapping_or_empty, text_or_empty,
};
use crate::wire::allows_wire;

fn display_state(evidence: Option<&Bound<'_, PyAny>>) -> PyResult<String> {
    let Some(evidence) = evidence else {
        return Ok("unprobed".to_owned());
    };
    if !evidence.is_truthy()? {
        return Ok("unprobed".to_owned());
    }
    let state = text_or_empty(get_or_none(evidence, "state")?.as_ref())?;
    Ok(match state.as_str() {
        "ok" => "ok",
        "stale-ok" => "stale-ok",
        "recommend-disable" | "confirmed-disabled" => "recommend-disable",
        _ => "pending",
    }
    .to_owned())
}

fn grants_of<'py>(
    py: Python<'py>,
    credential: &Bound<'py, PyAny>,
) -> PyResult<Vec<Bound<'py, PyAny>>> {
    let authorization = mapping_or_empty(py, get_or_none(credential, "authorization")?)?;
    let Some(grants) = get_or_none(&authorization, "models")? else {
        return Ok(Vec::new());
    };
    if !grants.is_truthy()? {
        return Ok(Vec::new());
    }
    grants.try_iter()?.collect()
}

fn derive_cell<'py>(
    py: Python<'py>,
    credential: &Bound<'py, PyAny>,
    wire_model_id: &str,
    model_ref: &Bound<'py, PyAny>,
    evidence: Option<&Bound<'py, PyAny>>,
) -> PyResult<Bound<'py, PyDict>> {
    let wanted = grant_key_of(model_ref)?;
    let mut enabled = false;
    for grant in grants_of(py, credential)? {
        if grant_key_of(&grant)? == wanted {
            enabled = allows_wire(&exclusion_set(&grant)?, wire_model_id);
            break;
        }
    }
    let probe = display_state(evidence)?;

    let model_copy = PyDict::new(py);
    let model_mapping = model_ref.cast::<PyDict>()?;
    for (key, value) in model_mapping.iter() {
        model_copy.set_item(key, value)?;
    }
    let credential_id = match get_or_none(credential, "credential_id")? {
        Some(value) => value,
        None => py.None().into_bound(py),
    };
    let cell = PyDict::new(py);
    cell.set_item("credential_id", credential_id)?;
    cell.set_item("wire_model_id", wire_model_id)?;
    cell.set_item("model_ref", model_copy)?;
    cell.set_item("probe", probe.as_str())?;
    cell.set_item("enabled", enabled)?;
    cell.set_item("recommend_disable", probe == "recommend-disable")?;
    cell.set_item("recommend_enable", probe == "ok" && !enabled)?;
    Ok(cell)
}

#[pyfunction]
pub fn derive_cell_state<'py>(
    py: Python<'py>,
    credential: &Bound<'py, PyAny>,
    wire_model_id: &str,
    model_ref: &Bound<'py, PyAny>,
    evidence: Option<&Bound<'py, PyAny>>,
) -> PyResult<Bound<'py, PyDict>> {
    derive_cell(py, credential, wire_model_id, model_ref, evidence)
}

#[pyfunction]
pub fn build_cell_states<'py>(
    py: Python<'py>,
    credentials: &Bound<'py, PyAny>,
    deployments_by_model: &Bound<'py, PyAny>,
    evidence_by_wire: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyList>> {
    let cells = PyList::empty(py);
    let items = deployments_by_model.call_method0("items")?;
    for credential in credentials.try_iter()? {
        let credential = credential?;
        for pair in items.try_iter()? {
            let pair = pair?;
            let key = pair.get_item(0)?;
            let creator = key.get_item(0)?;
            let model = key.get_item(1)?;
            let model_ref = PyDict::new(py);
            model_ref.set_item("creator_id", creator)?;
            model_ref.set_item("model_id", model)?;
            let deployments = pair.get_item(1)?;
            for deployment in deployments.try_iter()? {
                let deployment = deployment?;
                let wire = text_or_empty(get_or_none(&deployment, "wire_model_id")?.as_ref())?;
                if wire.is_empty() {
                    continue;
                }
                let evidence = get_or_none(evidence_by_wire, &wire)?;
                cells.append(derive_cell(
                    py,
                    &credential,
                    &wire,
                    &model_ref,
                    evidence.as_ref(),
                )?)?;
            }
        }
    }
    Ok(cells)
}
