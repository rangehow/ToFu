//! Incremental row-derivation memo, ported from
//! `lib/conversation_sync/settled_rows.py` (`DerivedRows` / `derive_rows`).
//!
//! `DerivedRows` itself stays the Python class so its `__reduce__`, attribute
//! shape and settled-row sharing semantics are unchanged. This module owns the
//! rebase/removed/position/fold state machine and calls the Python derivation.

use std::collections::BTreeSet;

use pyo3::prelude::*;
use pyo3::types::{PyAny, PyFrozenSet, PyList, PyTuple};

fn attr<'py>(value: &Bound<'py, PyAny>, name: &str) -> PyResult<Bound<'py, PyAny>> {
    value.getattr(name)
}

fn tuple_int(value: &Bound<'_, PyAny>) -> PyResult<Vec<i64>> {
    value
        .try_iter()?
        .map(|item| item?.extract::<i64>())
        .collect()
}

fn shared_ids(value: &Bound<'_, PyAny>) -> PyResult<std::collections::HashSet<i64>> {
    value
        .try_iter()?
        .map(|item| item?.extract::<i64>())
        .collect()
}

fn identity(value: &Bound<'_, PyAny>) -> usize {
    value.as_ptr() as usize
}

fn add_weight<'py>(
    weight: &Bound<'py, PyAny>,
    value: Option<&Bound<'py, PyAny>>,
) -> PyResult<Bound<'py, PyAny>> {
    match value {
        Some(value) => weight.call_method1("__add__", (value,)),
        None => Ok(weight.clone()),
    }
}

fn sub_weight<'py>(
    weight: &Bound<'py, PyAny>,
    value: Option<&Bound<'py, PyAny>>,
) -> PyResult<Bound<'py, PyAny>> {
    match value {
        Some(value) => weight.call_method1("__sub__", (value,)),
        None => Ok(weight.clone()),
    }
}

fn rows_list<'py>(rows: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyList>> {
    if let Ok(list) = rows.cast::<PyList>() {
        return Ok(list.clone());
    }
    let list = PyList::empty(rows.py());
    for row in rows.try_iter()? {
        list.append(row?)?;
    }
    Ok(list)
}

fn derived_rows_class<'py>(py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
    py.import("lib.conversation_sync.settled_rows")?
        .getattr("DerivedRows")
}

#[allow(clippy::too_many_arguments)]
fn make_memo<'py>(
    py: Python<'py>,
    rows: &Bound<'py, PyList>,
    derived: &Bound<'py, PyList>,
    live: &[usize],
    shared: &std::collections::HashSet<i64>,
    charge: i64,
    weight: &Bound<'py, PyAny>,
    distinct: bool,
) -> PyResult<Bound<'py, PyAny>> {
    let shared = PyFrozenSet::new(py, shared.iter())?;
    let live = PyTuple::new(py, live.iter())?;
    derived_rows_class(py)?.call1((
        PyTuple::new(py, rows.iter())?,
        PyTuple::new(py, derived.iter())?,
        live,
        shared,
        charge,
        weight,
        distinct,
    ))
}

fn derive_rows_of<'py>(
    derive: &Bound<'py, PyAny>,
    rows: &Bound<'py, PyList>,
    positions: &[usize],
) -> PyResult<Bound<'py, PyList>> {
    let selected = PyList::empty(rows.py());
    for position in positions {
        selected.append(rows.get_item(*position)?)?;
    }
    let derived = derive.call1((selected,))?;
    if let Ok(list) = derived.cast::<PyList>() {
        Ok(list.clone())
    } else {
        let list = PyList::empty(rows.py());
        for row in derived.try_iter()? {
            list.append(row?)?;
        }
        Ok(list)
    }
}

#[pyfunction]
#[allow(clippy::too_many_arguments)]
pub fn derive_rows<'py>(
    py: Python<'py>,
    rows: &Bound<'py, PyAny>,
    derive: &Bound<'py, PyAny>,
    previous: Option<&Bound<'py, PyAny>>,
    weigh: Option<&Bound<'py, PyAny>>,
    is_settled: &Bound<'py, PyAny>,
    retained_bytes: &Bound<'py, PyAny>,
) -> PyResult<(Bound<'py, PyList>, Bound<'py, PyAny>)> {
    let rows = rows_list(rows)?;
    let previous = previous.filter(|value| !value.is_none());
    let rebase = if let Some(previous) = previous {
        let inputs = attr(previous, "inputs")?;
        let mut offset = 0usize;
        let input_len = inputs.len()?;
        if rows.len() > 0 && input_len > 0 && !rows.get_item(0)?.is(&inputs.get_item(0)?) {
            let first = rows.get_item(0)?;
            let mut found = 0usize;
            for index in 1..input_len {
                if inputs.get_item(index)?.is(&first) {
                    found = index;
                    break;
                }
            }
            offset = found;
            if offset == 0 {
                return full_derive(py, &rows, derive, weigh, is_settled, retained_bytes);
            }
        }
        let remaining = input_len.saturating_sub(offset);
        if rows.len() < remaining {
            return full_derive(py, &rows, derive, weigh, is_settled, retained_bytes);
        }
        let compare = rows.len().min(remaining);
        let mut changed = Vec::new();
        for index in 0..compare {
            if !rows.get_item(index)?.is(&inputs.get_item(offset + index)?) {
                changed.push(index);
            }
        }
        Some((offset, changed))
    } else {
        None
    };
    let Some((offset, changed)) = rebase else {
        return full_derive(py, &rows, derive, weigh, is_settled, retained_bytes);
    };

    let previous = previous.unwrap();
    let inputs = attr(previous, "inputs")?;
    let outputs = attr(previous, "outputs")?;
    let live = tuple_int(&attr(previous, "live")?)?;
    let kept = inputs.len()?.saturating_sub(offset);
    if offset == 0 && changed.is_empty() && kept == rows.len() {
        let derived = PyList::empty(py);
        for index in 0..outputs.len()? {
            derived.append(outputs.get_item(index)?)?;
        }
        if !live.is_empty() {
            let positions: Vec<usize> = live.iter().map(|value| *value as usize).collect();
            let fresh = derive_rows_of(derive, &rows, &positions)?;
            for (position, output) in positions.iter().zip(fresh.iter()) {
                derived.set_item(*position, output)?;
            }
        }
        return Ok((derived, (*previous).clone()));
    }
    let live_set: std::collections::HashSet<usize> =
        live.iter().map(|value| *value as usize).collect();
    let mut removed = Vec::new();
    for index in 0..offset {
        if !live_set.contains(&index) {
            removed.push(outputs.get_item(index)?);
        }
    }
    for position in &changed {
        if !live_set.contains(&(offset + position)) {
            removed.push(outputs.get_item(offset + position)?);
        }
    }
    let distinct = attr(previous, "distinct")?.is_truthy()?;
    if !removed.is_empty() && !distinct {
        return full_derive(py, &rows, derive, weigh, is_settled, retained_bytes);
    }
    let mut shared = shared_ids(&attr(previous, "shared")?)?;
    let mut charge: i64 = attr(previous, "charge")?.extract()?;
    let mut weight = attr(previous, "weight")?;
    for removed in &removed {
        shared.remove(&(identity(removed) as i64));
        charge -= retained_bytes.call1((removed,))?.extract::<i64>()?;
        if let Some(weigh) = weigh {
            weight = sub_weight(&weight, Some(&weigh.call1((removed,))?))?;
        }
    }
    let mut positions = BTreeSet::new();
    for position in &live {
        if *position >= offset as i64 {
            positions.insert((*position as usize) - offset);
        }
    }
    positions.extend(changed.iter().copied());
    positions.extend(kept..rows.len());
    let positions_vec: Vec<usize> = positions.iter().copied().collect();
    let derived = PyList::empty(py);
    for index in offset..outputs.len()? {
        derived.append(outputs.get_item(index)?)?;
    }
    for index in kept..rows.len() {
        derived.append(rows.get_item(index)?)?;
    }
    let fresh = derive_rows_of(derive, &rows, &positions_vec)?;
    for (position, output) in positions_vec.iter().zip(fresh.iter()) {
        derived.set_item(*position, output)?;
    }
    let (live, shared, charge, weight, distinct) = fold_derived(
        py,
        &rows,
        &derived,
        &positions_vec,
        shared,
        charge,
        &weight,
        distinct,
        weigh,
        is_settled,
        retained_bytes,
    )?;
    let memo = make_memo(
        py, &rows, &derived, &live, &shared, charge, &weight, distinct,
    )?;
    Ok((derived, memo))
}

fn full_derive<'py>(
    py: Python<'py>,
    rows: &Bound<'py, PyList>,
    derive: &Bound<'py, PyAny>,
    weigh: Option<&Bound<'py, PyAny>>,
    is_settled: &Bound<'py, PyAny>,
    retained_bytes: &Bound<'py, PyAny>,
) -> PyResult<(Bound<'py, PyList>, Bound<'py, PyAny>)> {
    let derived = derive_rows_of(derive, rows, &(0..rows.len()).collect::<Vec<_>>())?;
    let positions: Vec<usize> = (0..rows.len()).collect();
    let zero = 0i64.into_pyobject(py)?;
    let (live, shared, charge, weight, distinct) = fold_derived(
        py,
        rows,
        &derived,
        &positions,
        Default::default(),
        0,
        zero.as_any(),
        true,
        weigh,
        is_settled,
        retained_bytes,
    )?;
    let memo = make_memo(
        py, rows, &derived, &live, &shared, charge, &weight, distinct,
    )?;
    Ok((derived, memo))
}

#[allow(clippy::too_many_arguments)]
type Folded<'py> = (
    Vec<usize>,
    std::collections::HashSet<i64>,
    i64,
    Bound<'py, PyAny>,
    bool,
);

#[allow(clippy::too_many_arguments)]
#[allow(clippy::type_complexity)]
fn fold_derived<'py>(
    _py: Python<'py>,
    rows: &Bound<'py, PyList>,
    derived: &Bound<'py, PyList>,
    positions: &[usize],
    mut shared: std::collections::HashSet<i64>,
    mut charge: i64,
    weight: &Bound<'py, PyAny>,
    mut distinct: bool,
    weigh: Option<&Bound<'py, PyAny>>,
    is_settled: &Bound<'py, PyAny>,
    retained_bytes: &Bound<'py, PyAny>,
) -> PyResult<Folded<'py>> {
    let mut added = std::collections::HashSet::new();
    let mut live = Vec::new();
    let mut weight = weight.clone();
    for position in positions {
        let output = derived.get_item(*position)?;
        if is_settled.call1((&output,))?.is_truthy()?
            && is_settled
                .call1((rows.get_item(*position)?,))?
                .is_truthy()?
        {
            let id = identity(&output) as i64;
            if shared.contains(&id) || added.contains(&id) {
                distinct = false;
            } else {
                added.insert(id);
                charge += retained_bytes.call1((&output,))?.extract::<i64>()?;
            }
            if let Some(weigh) = weigh {
                weight = add_weight(&weight, Some(&weigh.call1((&output,))?))?;
            }
        } else {
            live.push(*position);
        }
    }
    shared.extend(added);
    Ok((live, shared, charge, weight, distinct))
}
