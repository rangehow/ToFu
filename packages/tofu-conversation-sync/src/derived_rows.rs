//! Incremental row-derivation memo state machine, ported from
//! `lib/conversation_sync/settled_rows.py` (`DerivedRows` / `derive_rows`).
//!
//! Pure-Rust rebase/removed/position/fold state machine is always compiled in
//! `rlib` and exposed via `tofu-conversation-sync-cli`, with an optional PyO3
//! in-process binding under `--features python`.

use std::collections::{BTreeSet, HashSet};

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DeriveMode {
    Full,
    Noop,
    Incremental,
}

impl DeriveMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Noop => "noop",
            Self::Incremental => "incremental",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DerivePlan {
    pub mode: DeriveMode,
    pub offset: usize,
    pub kept: usize,
    pub removed_output_indices: Vec<usize>,
    pub positions: Vec<usize>,
}

/// Decide whether `input_ids` can incrementally rebase onto `prev_input_ids`,
/// returning exact removed previous-output indices and sorted positions to derive.
pub fn plan_derive_rows(
    input_ids: &[u64],
    prev_input_ids: Option<&[u64]>,
    prev_live: &[usize],
    prev_distinct: bool,
) -> DerivePlan {
    let full = || DerivePlan {
        mode: DeriveMode::Full,
        offset: 0,
        kept: 0,
        removed_output_indices: Vec::new(),
        positions: (0..input_ids.len()).collect(),
    };

    let Some(prev_inputs) = prev_input_ids else {
        return full();
    };

    let mut offset = 0usize;
    if !input_ids.is_empty() && !prev_inputs.is_empty() && input_ids[0] != prev_inputs[0] {
        let first = input_ids[0];
        offset = prev_inputs
            .iter()
            .enumerate()
            .skip(1)
            .find_map(|(idx, &id)| (id == first).then_some(idx))
            .unwrap_or(0);
        if offset == 0 {
            return full();
        }
    }

    let remaining = prev_inputs.len().saturating_sub(offset);
    if input_ids.len() < remaining {
        return full();
    }

    let compare = input_ids.len().min(remaining);
    let mut changed = Vec::new();
    for idx in 0..compare {
        if input_ids[idx] != prev_inputs[offset + idx] {
            changed.push(idx);
        }
    }

    let kept = remaining;
    if offset == 0 && changed.is_empty() && kept == input_ids.len() {
        return DerivePlan {
            mode: DeriveMode::Noop,
            offset: 0,
            kept,
            removed_output_indices: Vec::new(),
            positions: prev_live.to_vec(),
        };
    }

    let live_set: HashSet<usize> = prev_live.iter().copied().collect();
    let mut removed_output_indices = Vec::new();
    for idx in 0..offset {
        if !live_set.contains(&idx) {
            removed_output_indices.push(idx);
        }
    }
    for &pos in &changed {
        if !live_set.contains(&(offset + pos)) {
            removed_output_indices.push(offset + pos);
        }
    }

    if !removed_output_indices.is_empty() && !prev_distinct {
        return full();
    }

    let mut positions = BTreeSet::new();
    for &pos in prev_live {
        if pos >= offset {
            positions.insert(pos - offset);
        }
    }
    positions.extend(changed.iter().copied());
    positions.extend(kept..input_ids.len());

    DerivePlan {
        mode: DeriveMode::Incremental,
        offset,
        kept,
        removed_output_indices,
        positions: positions.into_iter().collect(),
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FoldResult {
    pub live: Vec<usize>,
    pub shared: Vec<u64>,
    pub charge: i64,
    pub distinct: bool,
    pub weighed_positions: Vec<usize>,
}

/// Fold freshly derived rows into the memo state.
#[allow(clippy::too_many_arguments)]
pub fn fold_derived_rows(
    positions: &[usize],
    output_ids: &[u64],
    input_settled: &[bool],
    output_settled: &[bool],
    output_bytes: &[i64],
    removed_output_ids: &[u64],
    removed_output_bytes: &[i64],
    initial_shared: &[u64],
    initial_charge: i64,
    initial_distinct: bool,
) -> Result<FoldResult, String> {
    let n = positions.len();
    if output_ids.len() != n
        || input_settled.len() != n
        || output_settled.len() != n
        || output_bytes.len() != n
    {
        return Err("fold_derived_rows arrays must have matching lengths".to_owned());
    }
    if removed_output_ids.len() != removed_output_bytes.len() {
        return Err("removed_output arrays must have matching lengths".to_owned());
    }

    let mut shared: HashSet<u64> = initial_shared.iter().copied().collect();
    let mut charge = initial_charge;
    for (id, bytes) in removed_output_ids.iter().zip(removed_output_bytes.iter()) {
        shared.remove(id);
        charge -= *bytes;
    }

    let mut added = HashSet::new();
    let mut live = Vec::new();
    let mut weighed_positions = Vec::new();
    let mut distinct = initial_distinct;

    for idx in 0..n {
        if output_settled[idx] && input_settled[idx] {
            let id = output_ids[idx];
            if shared.contains(&id) || added.contains(&id) {
                distinct = false;
            } else {
                added.insert(id);
                charge += output_bytes[idx];
            }
            weighed_positions.push(positions[idx]);
        } else {
            live.push(positions[idx]);
        }
    }

    shared.extend(added);
    let mut shared_sorted: Vec<u64> = shared.into_iter().collect();
    shared_sorted.sort_unstable();

    Ok(FoldResult {
        live,
        shared: shared_sorted,
        charge,
        distinct,
        weighed_positions,
    })
}

#[cfg(feature = "python")]
mod python {
    use super::*;
    use pyo3::prelude::*;
    use pyo3::types::{PyAny, PyFrozenSet, PyList, PyTuple};

    fn attr<'py>(value: &Bound<'py, PyAny>, name: &str) -> PyResult<Bound<'py, PyAny>> {
        value.getattr(name)
    }

    fn tuple_usize(value: &Bound<'_, PyAny>) -> PyResult<Vec<usize>> {
        value
            .try_iter()?
            .map(|item| item?.extract::<usize>())
            .collect()
    }

    fn shared_ids(value: &Bound<'_, PyAny>) -> PyResult<Vec<u64>> {
        value
            .try_iter()?
            .map(|item| item?.extract::<i64>().map(|v| v as u64))
            .collect()
    }

    fn identity(value: &Bound<'_, PyAny>) -> u64 {
        value.as_ptr() as usize as u64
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
        shared: &[u64],
        charge: i64,
        weight: &Bound<'py, PyAny>,
        distinct: bool,
    ) -> PyResult<Bound<'py, PyAny>> {
        let shared_i64: Vec<i64> = shared.iter().map(|&v| v as i64).collect();
        let shared = PyFrozenSet::new(py, shared_i64.iter())?;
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
        let input_ids: Vec<u64> = (0..rows.len())
            .map(|i| Ok(identity(&rows.get_item(i)?)))
            .collect::<PyResult<_>>()?;
        let previous = previous.filter(|v| !v.is_none());

        let (prev_input_ids, prev_live, prev_distinct) = if let Some(prev) = previous {
            let prev_inputs = attr(prev, "inputs")?;
            let ids: Vec<u64> = (0..prev_inputs.len()?)
                .map(|i| Ok(identity(&prev_inputs.get_item(i)?)))
                .collect::<PyResult<_>>()?;
            let live = tuple_usize(&attr(prev, "live")?)?;
            let distinct = attr(prev, "distinct")?.is_truthy()?;
            (Some(ids), live, distinct)
        } else {
            (None, Vec::new(), true)
        };

        let plan = plan_derive_rows(
            &input_ids,
            prev_input_ids.as_deref(),
            &prev_live,
            prev_distinct,
        );

        match plan.mode {
            DeriveMode::Noop => {
                let prev = previous.unwrap();
                let outputs = attr(prev, "outputs")?;
                let derived = PyList::empty(py);
                for index in 0..outputs.len()? {
                    derived.append(outputs.get_item(index)?)?;
                }
                if !plan.positions.is_empty() {
                    let fresh = derive_rows_of(derive, &rows, &plan.positions)?;
                    for (pos, output) in plan.positions.iter().zip(fresh.iter()) {
                        derived.set_item(*pos, output)?;
                    }
                }
                Ok((derived, (*prev).clone()))
            }
            DeriveMode::Full => {
                let derived = derive_rows_of(derive, &rows, &plan.positions)?;
                let zero = 0i64.into_pyobject(py)?;
                fold_and_make(
                    py,
                    &rows,
                    &derived,
                    &plan.positions,
                    &[],
                    &[],
                    &[],
                    0,
                    zero.as_any(),
                    true,
                    weigh,
                    is_settled,
                    retained_bytes,
                )
            }
            DeriveMode::Incremental => {
                let prev = previous.unwrap();
                let outputs = attr(prev, "outputs")?;
                let mut removed_ids = Vec::with_capacity(plan.removed_output_indices.len());
                let mut removed_bytes = Vec::with_capacity(plan.removed_output_indices.len());
                let mut weight = attr(prev, "weight")?;
                for &idx in &plan.removed_output_indices {
                    let item = outputs.get_item(idx)?;
                    removed_ids.push(identity(&item));
                    removed_bytes.push(retained_bytes.call1((&item,))?.extract::<i64>()?);
                    if let Some(weigh) = weigh {
                        weight = weight.call_method1("__sub__", (weigh.call1((&item,))?,))?;
                    }
                }
                let derived = PyList::empty(py);
                for idx in plan.offset..outputs.len()? {
                    derived.append(outputs.get_item(idx)?)?;
                }
                for idx in plan.kept..rows.len() {
                    derived.append(rows.get_item(idx)?)?;
                }
                let fresh = derive_rows_of(derive, &rows, &plan.positions)?;
                for (pos, output) in plan.positions.iter().zip(fresh.iter()) {
                    derived.set_item(*pos, output)?;
                }
                let prev_shared = shared_ids(&attr(prev, "shared")?)?;
                let prev_charge: i64 = attr(prev, "charge")?.extract()?;
                fold_and_make(
                    py,
                    &rows,
                    &derived,
                    &plan.positions,
                    &removed_ids,
                    &removed_bytes,
                    &prev_shared,
                    prev_charge,
                    &weight,
                    prev_distinct,
                    weigh,
                    is_settled,
                    retained_bytes,
                )
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn fold_and_make<'py>(
        py: Python<'py>,
        rows: &Bound<'py, PyList>,
        derived: &Bound<'py, PyList>,
        positions: &[usize],
        removed_ids: &[u64],
        removed_bytes: &[i64],
        initial_shared: &[u64],
        initial_charge: i64,
        weight: &Bound<'py, PyAny>,
        initial_distinct: bool,
        weigh: Option<&Bound<'py, PyAny>>,
        is_settled: &Bound<'py, PyAny>,
        retained_bytes: &Bound<'py, PyAny>,
    ) -> PyResult<(Bound<'py, PyList>, Bound<'py, PyAny>)> {
        let mut output_ids = Vec::with_capacity(positions.len());
        let mut input_settled = Vec::with_capacity(positions.len());
        let mut output_settled = Vec::with_capacity(positions.len());
        let mut output_bytes = Vec::with_capacity(positions.len());
        for &pos in positions {
            let output = derived.get_item(pos)?;
            let out_s = is_settled.call1((&output,))?.is_truthy()?;
            let in_s = if out_s {
                is_settled.call1((rows.get_item(pos)?,))?.is_truthy()?
            } else {
                false
            };
            let bytes = if out_s && in_s {
                retained_bytes.call1((&output,))?.extract::<i64>()?
            } else {
                0
            };
            output_ids.push(identity(&output));
            input_settled.push(in_s);
            output_settled.push(out_s);
            output_bytes.push(bytes);
        }
        let folded = fold_derived_rows(
            positions,
            &output_ids,
            &input_settled,
            &output_settled,
            &output_bytes,
            removed_ids,
            removed_bytes,
            initial_shared,
            initial_charge,
            initial_distinct,
        )
        .map_err(pyo3::exceptions::PyValueError::new_err)?;
        let mut weight = weight.clone();
        if let Some(weigh) = weigh {
            for pos in &folded.weighed_positions {
                let output = derived.get_item(*pos)?;
                weight = weight.call_method1("__add__", (weigh.call1((&output,))?,))?;
            }
        }
        let memo = make_memo(
            py,
            rows,
            derived,
            &folded.live,
            &folded.shared,
            folded.charge,
            &weight,
            folded.distinct,
        )?;
        Ok((derived.clone(), memo))
    }
}

#[cfg(feature = "python")]
pub use python::derive_rows;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_handles_full_noop_shift_and_replace() {
        let p0 = plan_derive_rows(&[1, 2, 3], None, &[], true);
        assert_eq!(p0.mode, DeriveMode::Full);
        assert_eq!(p0.positions, vec![0, 1, 2]);

        let p1 = plan_derive_rows(&[1, 2, 3], Some(&[1, 2, 3]), &[2], true);
        assert_eq!(p1.mode, DeriveMode::Noop);
        assert_eq!(p1.positions, vec![2]);

        // Drop first item (offset=1) and append item 4.
        let p2 = plan_derive_rows(&[2, 3, 4], Some(&[1, 2, 3]), &[2], true);
        assert_eq!(p2.mode, DeriveMode::Incremental);
        assert_eq!(p2.offset, 1);
        assert_eq!(p2.kept, 2);
        assert_eq!(p2.removed_output_indices, vec![0]);
        assert_eq!(p2.positions, vec![1, 2]);

        // Non-distinct with removals forces full rebuild.
        let p3 = plan_derive_rows(&[2, 3, 4], Some(&[1, 2, 3]), &[2], false);
        assert_eq!(p3.mode, DeriveMode::Full);
    }

    #[test]
    fn fold_tracks_distinct_shared_charge_and_live() {
        let folded = fold_derived_rows(
            &[0, 1, 2],
            &[100, 100, 200],
            &[true, true, false],
            &[true, true, true],
            &[64, 64, 32],
            &[],
            &[],
            &[],
            0,
            true,
        )
        .unwrap();
        assert_eq!(folded.live, vec![2]);
        assert_eq!(folded.shared, vec![100]);
        assert_eq!(folded.charge, 64);
        assert!(!folded.distinct);
        assert_eq!(folded.weighed_positions, vec![0, 1]);
    }
}
