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
