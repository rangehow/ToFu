//! Deterministic Simulation Testing (DST) harness with seeded `ChaCha8Rng`,
//! `DeterministicVfs::crash_fork()` power-loss injection, and exact `BTreeMap`
//! reference oracle verification.
//!
//! ## Responsibility
//! Exercises every `TofuEngine` operation (`put`, `delete`, `scan_prefix`,
//! `scan_range`, `create_branch`, `delete_branch`, `diff_branches`,
//! `merge_branch`, `put_blob`, `create_snapshot_pin`, `release_snapshot_pin`,
//! `checkpoint`, `pack_segments`, `collect_garbage`) interleaved with random
//! power-loss crashes (`crash_fork()` + torn WAL tails) and verifies every step
//! against an exact in-memory reference model across arbitrary seeds.
//!
//! ## Determinism Invariant
//! Given the same [`DstConfig`] (same `seed`, `steps`, `encrypted`), the
//! workload sequence, keyspace, branch topology, and crash points are 100%
//! reproducible.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use rand::Rng;
use rand::SeedableRng;
use rand_chacha::ChaCha8Rng;

use crate::block::BlockId;
use crate::cow_btree::{ConflictPolicy, TreeDiff};
use crate::crypto::EncryptionKey;
use crate::engine::{BranchOrigin, EngineConfig, TofuEngine, MAIN_BRANCH};
use crate::error::{EngineError, Result};
use crate::scope::Scope;
use crate::vfs::DeterministicVfs;
use crate::wal::Durability;

/// Configuration for a single deterministic simulation run.
#[derive(Clone, Debug)]
pub struct DstConfig {
    /// Deterministic PRNG seed (`ChaCha8Rng`).
    pub seed: u64,
    /// Number of randomized engine operations to execute.
    pub steps: usize,
    /// Enable AES-256-GCM at-rest encryption for this run.
    pub encrypted: bool,
    /// Minimum number of simulated power-loss crashes (`crash_fork()`) per run.
    pub crashes: usize,
}

impl Default for DstConfig {
    fn default() -> Self {
        Self {
            seed: 42,
            steps: 120,
            encrypted: false,
            crashes: 6,
        }
    }
}

/// Telemetry summary returned by [`run_dst_simulation`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DstReport {
    pub seed: u64,
    pub encrypted: bool,
    pub steps_executed: usize,
    pub crashes_simulated: usize,
    pub transactions_committed: u64,
    pub branches_created: u64,
    pub branches_deleted: u64,
    pub diffs_verified: u64,
    pub merges_verified: u64,
    pub pins_created: u64,
    pub pins_released: u64,
    pub blobs_stored: u64,
    pub checkpoints_run: u64,
    pub packs_run: u64,
    pub gcs_run: u64,
    pub offline_verifications: u64,
}

#[derive(Clone, Debug)]
struct OracleBranch {
    data: BTreeMap<Vec<u8>, Vec<u8>>,
    parent: Option<String>,
    base_data: BTreeMap<Vec<u8>, Vec<u8>>,
    generation: u64,
}

#[derive(Default)]
struct Oracle {
    branches: BTreeMap<(Scope, String), OracleBranch>,
    pins: BTreeMap<(Scope, String), BTreeMap<Vec<u8>, Vec<u8>>>,
    blobs: BTreeMap<(Scope, BlockId), Vec<u8>>,
}

impl Oracle {
    fn ensure_main(&mut self, scope: &Scope) -> &mut OracleBranch {
        self.branches
            .entry((scope.clone(), MAIN_BRANCH.to_string()))
            .or_insert_with(|| OracleBranch {
                data: BTreeMap::new(),
                parent: None,
                base_data: BTreeMap::new(),
                generation: 0,
            })
    }

    fn branch_names(&self, scope: &Scope) -> Vec<String> {
        let mut names: Vec<String> = self
            .branches
            .keys()
            .filter(|(s, _)| s == scope)
            .map(|(_, n)| n.clone())
            .collect();
        if !names.iter().any(|n| n == MAIN_BRANCH) {
            names.push(MAIN_BRANCH.to_string());
            names.sort();
        }
        names
    }

    fn pin_names(&self, scope: &Scope) -> Vec<String> {
        self.pins
            .keys()
            .filter(|(s, _)| s == scope)
            .map(|(_, id)| id.clone())
            .collect()
    }

    fn get_branch_data(&self, scope: &Scope, name: &str) -> BTreeMap<Vec<u8>, Vec<u8>> {
        self.branches
            .get(&(scope.clone(), name.to_string()))
            .map(|b| b.data.clone())
            .unwrap_or_default()
    }
}

/// Runs a complete deterministic simulation testing session for `config` and
/// asserts exact equivalence with an in-memory `BTreeMap` oracle at every step
/// and after every simulated power-loss crash.
pub fn run_dst_simulation(config: DstConfig) -> Result<DstReport> {
    let mut rng = ChaCha8Rng::seed_from_u64(config.seed);
    let data_dir = Path::new("/sim/store");
    let mut vfs = Arc::new(DeterministicVfs::with_durable_root("/sim"));

    let key = if config.encrypted {
        let mut raw = [0u8; 32];
        rng.fill(&mut raw);
        Some(EncryptionKey::from_bytes(raw))
    } else {
        None
    };

    let make_cfg = || EngineConfig {
        durability: Durability::Strict,
        encryption_key: key.clone(),
        block_cache_bytes: 512 * 1024, // Keep small in DST to exercise cache eviction too!
        auto_maintenance: false,
    };

    let mut engine = TofuEngine::open_with_vfs(data_dir, vfs.clone(), make_cfg())?;

    let scopes = vec![
        Scope::new("tenant-alpha", "alice")?,
        Scope::new("tenant-beta", "bob")?,
    ];
    let mut oracle = Oracle::default();
    for s in &scopes {
        oracle.ensure_main(s);
    }

    let mut report = DstReport {
        seed: config.seed,
        encrypted: config.encrypted,
        ..Default::default()
    };

    let crash_interval = config
        .steps
        .checked_div(config.crashes)
        .map_or(usize::MAX, |n| n.max(1));

    let mut next_branch_id = 1u64;
    let mut next_pin_id = 1u64;

    for step in 0..config.steps {
        let scope = scopes[rng.random_range(0..scopes.len())].clone();
        let op_roll: u32 = rng.random_range(0..100);

        match op_roll {
            // 0..38: Transactional batch puts + deletes with read-your-writes & prefix checks.
            0..=37 => {
                let names = oracle.branch_names(&scope);
                let branch = names[rng.random_range(0..names.len())].clone();
                let mut tx = engine.begin_tx(&scope, &branch)?;
                let mut expected = oracle.get_branch_data(&scope, &branch);

                let num_ops = rng.random_range(1..=10);
                let mut touched_keys = Vec::new();
                for _ in 0..num_ops {
                    let key_bytes = random_key(&mut rng);
                    if rng.random_bool(0.72) {
                        let val_bytes = random_value(&mut rng);
                        tx.put(key_bytes.clone(), val_bytes.clone());
                        expected.insert(key_bytes.clone(), val_bytes);
                    } else {
                        tx.delete(key_bytes.clone());
                        expected.remove(&key_bytes);
                    }
                    touched_keys.push(key_bytes);
                }

                // Verify read-your-writes inside the open WriteTx!
                for k in &touched_keys {
                    let got = tx.get(k)?;
                    let want = expected.get(k).cloned();
                    if got != want {
                        return Err(EngineError::Corruption(format!(
                            "DST seed {} step {step}: WriteTx RYW mismatch on key {k:?}",
                            config.seed
                        )));
                    }
                }
                let pfx = random_prefix(&mut rng);
                let tx_scan = tx.scan_prefix(&pfx)?;
                let oracle_scan: Vec<(Vec<u8>, Vec<u8>)> = expected
                    .iter()
                    .filter(|(k, _)| k.starts_with(&pfx))
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                if tx_scan != oracle_scan {
                    return Err(EngineError::Corruption(format!(
                        "DST seed {} step {step}: WriteTx scan_prefix mismatch",
                        config.seed
                    )));
                }

                let receipt = engine.commit_tx(tx)?;
                let ob = oracle
                    .branches
                    .entry((scope.clone(), branch.clone()))
                    .or_insert_with(|| OracleBranch {
                        data: BTreeMap::new(),
                        parent: None,
                        base_data: BTreeMap::new(),
                        generation: 0,
                    });
                ob.data = expected;
                ob.generation = receipt.branch_generation;
                report.transactions_committed += 1;
            }

            // 38..48: ReadSnapshot scan_prefix + scan_range verification.
            38..=47 => {
                let names = oracle.branch_names(&scope);
                let branch = &names[rng.random_range(0..names.len())];
                let snap = engine.begin_read(&scope, branch)?;
                let expected = oracle.get_branch_data(&scope, branch);

                let pfx = random_prefix(&mut rng);
                let got_pfx = snap.scan_prefix(&pfx)?;
                let want_pfx: Vec<(Vec<u8>, Vec<u8>)> = expected
                    .iter()
                    .filter(|(k, _)| k.starts_with(&pfx))
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                if got_pfx != want_pfx {
                    return Err(EngineError::Corruption(format!(
                        "DST seed {} step {step}: ReadSnapshot scan_prefix mismatch on {branch}",
                        config.seed
                    )));
                }

                let start_k = random_key(&mut rng);
                let end_k = random_key(&mut rng);
                let (s, e) = if start_k <= end_k {
                    (start_k, end_k)
                } else {
                    (end_k, start_k)
                };
                let limit = rng.random_range(1..=15);
                let got_rng = snap.scan_range(Some(&s), Some(&e), Some(limit))?;
                let want_rng: Vec<(Vec<u8>, Vec<u8>)> = expected
                    .range(s..e)
                    .take(limit)
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                if got_rng != want_rng {
                    return Err(EngineError::Corruption(format!(
                        "DST seed {} step {step}: ReadSnapshot scan_range mismatch on {branch}",
                        config.seed
                    )));
                }
            }

            // 48..58: O(1) COW branch fork.
            48..=57 => {
                let names = oracle.branch_names(&scope);
                if names.len() < 8 {
                    let new_name = format!("br-{next_branch_id}");
                    next_branch_id += 1;
                    let pins = oracle.pin_names(&scope);

                    let (origin, initial_data, parent_name) =
                        if !pins.is_empty() && rng.random_bool(0.25) {
                            let pin_id = pins[rng.random_range(0..pins.len())].clone();
                            let d = oracle
                                .pins
                                .get(&(scope.clone(), pin_id.clone()))
                                .cloned()
                                .unwrap_or_default();
                            (BranchOrigin::SnapshotPin(pin_id), d, None)
                        } else if rng.random_bool(0.15) {
                            (BranchOrigin::Empty, BTreeMap::new(), None)
                        } else {
                            let src = names[rng.random_range(0..names.len())].clone();
                            let d = oracle.get_branch_data(&scope, &src);
                            (BranchOrigin::Branch(src.clone()), d, Some(src))
                        };

                    let info = engine.create_branch(&scope, &new_name, origin)?;
                    oracle.branches.insert(
                        (scope.clone(), new_name),
                        OracleBranch {
                            data: initial_data.clone(),
                            parent: info.parent_branch.or(parent_name),
                            base_data: initial_data,
                            generation: info.generation,
                        },
                    );
                    report.branches_created += 1;
                }
            }

            // 58..64: Delete a non-main branch.
            58..=63 => {
                let non_main: Vec<String> = oracle
                    .branch_names(&scope)
                    .into_iter()
                    .filter(|n| n != MAIN_BRANCH)
                    .collect();
                if !non_main.is_empty() {
                    let target = non_main[rng.random_range(0..non_main.len())].clone();
                    let expected_gen = oracle
                        .branches
                        .get(&(scope.clone(), target.clone()))
                        .unwrap()
                        .generation;
                    engine.delete_branch(&scope, &target, expected_gen)?;
                    oracle.branches.remove(&(scope.clone(), target));
                    report.branches_deleted += 1;
                }
            }

            // 64..73: Structural COW diff verification against oracle!
            64..=72 => {
                let names = oracle.branch_names(&scope);
                let a = &names[rng.random_range(0..names.len())];
                let b = &names[rng.random_range(0..names.len())];
                let (got_diffs, _stats) = engine.diff_branches(&scope, a, b)?;
                let want_diffs = oracle_diff(
                    &oracle.get_branch_data(&scope, a),
                    &oracle.get_branch_data(&scope, b),
                );
                if got_diffs != want_diffs {
                    return Err(EngineError::Corruption(format!(
                        "DST seed {} step {step}: diff_branches({a}, {b}) mismatch",
                        config.seed
                    )));
                }
                report.diffs_verified += 1;
            }

            // 73..81: 3-way structural merge verification against oracle!
            73..=80 => {
                let names = oracle.branch_names(&scope);
                if names.len() >= 2 {
                    let src_idx = rng.random_range(0..names.len());
                    let mut dst_idx = rng.random_range(0..names.len());
                    if dst_idx == src_idx {
                        dst_idx = (src_idx + 1) % names.len();
                    }
                    let src_name = names[src_idx].clone();
                    let dst_name = names[dst_idx].clone();
                    let policy = match rng.random_range(0..3) {
                        0 => ConflictPolicy::AbortOnConflict,
                        1 => ConflictPolicy::SourceWins,
                        _ => ConflictPolicy::DestinationWins,
                    };

                    let outcome = engine.merge_branch(&scope, &src_name, &dst_name, policy)?;

                    let src_ob = oracle
                        .branches
                        .get(&(scope.clone(), src_name.clone()))
                        .cloned()
                        .unwrap();
                    let dst_ob = oracle
                        .branches
                        .get(&(scope.clone(), dst_name.clone()))
                        .cloned()
                        .unwrap();

                    let base_data = if dst_ob.parent.as_deref() == Some(src_name.as_str())
                        && src_ob.parent.as_deref() != Some(dst_name.as_str())
                    {
                        dst_ob.base_data.clone()
                    } else {
                        src_ob.base_data.clone()
                    };

                    let want = oracle_merge(&base_data, &src_ob.data, &dst_ob.data, policy);
                    let got_conflict_keys: Vec<Vec<u8>> =
                        outcome.conflicts.iter().map(|c| c.key.clone()).collect();

                    if outcome.merged != want.merged || got_conflict_keys != want.conflict_keys {
                        return Err(EngineError::Corruption(format!(
                            "DST seed {} step {step}: merge_branch({src_name}->{dst_name}, {policy:?}) conflict/merged mismatch (got merged={} conflicts={got_conflict_keys:?}, want merged={} conflicts={:?})",
                            config.seed, outcome.merged, want.merged, want.conflict_keys
                        )));
                    }

                    if want.merged {
                        let dst_entry = oracle
                            .branches
                            .get_mut(&(scope.clone(), dst_name.clone()))
                            .unwrap();
                        dst_entry.data = want.data;
                        dst_entry.generation = outcome.dst_generation;
                        if src_ob.parent.as_deref() == Some(dst_name.as_str()) {
                            if let Some(s_entry) =
                                oracle.branches.get_mut(&(scope.clone(), src_name.clone()))
                            {
                                s_entry.base_data = src_ob.data;
                            }
                        }
                    }

                    // Verify resulting dst branch matches oracle!
                    let snap = engine.begin_read(&scope, &dst_name)?;
                    let actual_rows = snap.scan_range(None, None, None)?;
                    let expected_rows: Vec<(Vec<u8>, Vec<u8>)> = oracle
                        .get_branch_data(&scope, &dst_name)
                        .into_iter()
                        .collect();
                    if actual_rows != expected_rows {
                        return Err(EngineError::Corruption(format!(
                            "DST seed {} step {step}: post-merge branch data mismatch",
                            config.seed
                        )));
                    }
                    report.merges_verified += 1;
                }
            }

            // 81..87: Snapshot pin create / release.
            81..=86 => {
                let existing_pins = oracle.pin_names(&scope);
                if existing_pins.len() < 4 && rng.random_bool(0.7) {
                    let names = oracle.branch_names(&scope);
                    let src = &names[rng.random_range(0..names.len())];
                    let pin_id = format!("pin-{next_pin_id}");
                    next_pin_id += 1;
                    engine.create_snapshot_pin(&scope, &pin_id, src)?;
                    let frozen = oracle.get_branch_data(&scope, src);
                    oracle.pins.insert((scope.clone(), pin_id), frozen);
                    report.pins_created += 1;
                } else if !existing_pins.is_empty() {
                    let pin_id = existing_pins[rng.random_range(0..existing_pins.len())].clone();
                    engine.release_snapshot_pin(&scope, &pin_id)?;
                    oracle.pins.remove(&(scope.clone(), pin_id));
                    report.pins_released += 1;
                }
            }

            // 87..92: Chunked blob put / delete.
            87..=91 => {
                let len = if rng.random_bool(0.15) {
                    // Exercise multi-chunk > 1 MiB blob periodically!
                    1_050_000 + rng.random_range(0..4096)
                } else {
                    rng.random_range(0..=4096)
                };
                let mut data = vec![0u8; len];
                // Fill with pattern + random tail so zstd & sha256 both run fast & accurately.
                let fill_byte: u8 = rng.random();
                data.fill(fill_byte);
                let tail_start = len.saturating_sub(64);
                rng.fill(&mut data[tail_start..]);

                let bref = engine.put_blob(&scope, &data)?;
                oracle.blobs.insert((scope.clone(), bref.id), data);
                report.blobs_stored += 1;
            }

            // 92..95: Checkpoint.
            92..=94 => {
                engine.checkpoint()?;
                report.checkpoints_run += 1;
            }

            // 95..97: Pack segments.
            95..=96 => {
                engine.pack_segments()?;
                report.packs_run += 1;
            }

            // 97..100: Mark-and-sweep GC.
            _ => {
                engine.collect_garbage()?;
                report.gcs_run += 1;
            }
        }

        report.steps_executed += 1;

        // Trigger simulated power-loss crash at deterministic intervals!
        let should_crash = report.crashes_simulated < config.crashes
            && ((step + 1) % crash_interval == 0 || step + 1 == config.steps);
        if should_crash {
            drop(engine);

            let crashed = if report.crashes_simulated % 3 == 1 {
                // Inject a torn uncommitted WAL tail on every 3rd crash!
                let active_wal = find_active_wal_path(vfs.as_ref(), data_dir);
                if let Some(wal_p) = active_wal {
                    let mut junk = vec![0u8; rng.random_range(5..=64)];
                    rng.fill(&mut junk[..]);
                    Arc::new(vfs.crash_fork_with_torn_tail(&wal_p, &junk))
                } else {
                    Arc::new(vfs.crash_fork())
                }
            } else {
                Arc::new(vfs.crash_fork())
            };

            // Offline read-only verification on the crashed disk image!
            TofuEngine::verify_offline_with_vfs(data_dir, crashed.clone(), key.clone())?;
            report.offline_verifications += 1;

            // Reopen after crash and exhaustively verify EVERY branch, pin, and blob!
            vfs = crashed;
            engine = TofuEngine::open_with_vfs(data_dir, vfs.clone(), make_cfg())?;
            report.crashes_simulated += 1;

            verify_engine_matches_oracle(&engine, &oracle, &scopes, config.seed, step)?;
        }
    }

    // Final exhaustive oracle check + offline verify.
    verify_engine_matches_oracle(&engine, &oracle, &scopes, config.seed, config.steps)?;
    drop(engine);
    TofuEngine::verify_offline_with_vfs(data_dir, vfs, key)?;
    report.offline_verifications += 1;

    Ok(report)
}

fn find_active_wal_path(vfs: &DeterministicVfs, data_dir: &Path) -> Option<std::path::PathBuf> {
    use crate::vfs::Vfs;
    let entries = vfs.read_dir(data_dir).ok()?;
    entries
        .into_iter()
        .find(|e| e.file_name.starts_with("active_") && e.file_name.ends_with(".wal"))
        .map(|e| e.path)
}

fn verify_engine_matches_oracle(
    engine: &TofuEngine,
    oracle: &Oracle,
    scopes: &[Scope],
    seed: u64,
    step: usize,
) -> Result<()> {
    for scope in scopes {
        let mut engine_branches: Vec<String> = engine
            .list_branches(scope)?
            .into_iter()
            .map(|b| b.name)
            .collect();
        engine_branches.sort();
        let mut oracle_branches = oracle.branch_names(scope);
        oracle_branches.sort();
        if engine_branches != oracle_branches {
            return Err(EngineError::Corruption(format!(
                "DST seed {seed} step {step}: branch list mismatch in {scope}: engine={engine_branches:?} oracle={oracle_branches:?}"
            )));
        }

        for branch in &oracle_branches {
            let snap = engine.begin_read(scope, branch)?;
            let got = snap.scan_range(None, None, None)?;
            let want: Vec<(Vec<u8>, Vec<u8>)> = oracle
                .get_branch_data(scope, branch)
                .into_iter()
                .collect();
            if got != want {
                return Err(EngineError::Corruption(format!(
                    "DST seed {seed} step {step}: post-crash data mismatch on {scope}/{branch} (got {} keys, want {} keys)",
                    got.len(),
                    want.len()
                )));
            }
        }

        for pin_id in oracle.pin_names(scope) {
            let snap = engine.open_snapshot_pin(scope, &pin_id)?;
            let got = snap.scan_range(None, None, None)?;
            let want: Vec<(Vec<u8>, Vec<u8>)> = oracle
                .pins
                .get(&(scope.clone(), pin_id.clone()))
                .unwrap()
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            if got != want {
                return Err(EngineError::Corruption(format!(
                    "DST seed {seed} step {step}: post-crash snapshot pin mismatch on {scope}/{pin_id}"
                )));
            }
        }
    }

    for ((scope, blob_id), want_bytes) in &oracle.blobs {
        let got = engine.get_blob(scope, blob_id)?;
        if got.as_deref() != Some(want_bytes.as_slice()) {
            return Err(EngineError::Corruption(format!(
                "DST seed {seed} step {step}: post-crash blob mismatch for {blob_id}"
            )));
        }
    }

    Ok(())
}

fn oracle_diff(
    left: &BTreeMap<Vec<u8>, Vec<u8>>,
    right: &BTreeMap<Vec<u8>, Vec<u8>>,
) -> Vec<TreeDiff> {
    let mut keys: Vec<&Vec<u8>> = left.keys().chain(right.keys()).collect();
    keys.sort();
    keys.dedup();
    let mut out = Vec::new();
    for k in keys {
        match (left.get(k), right.get(k)) {
            (None, Some(v)) => out.push(TreeDiff::Added {
                key: k.clone(),
                value: v.clone(),
            }),
            (Some(v), None) => out.push(TreeDiff::Removed {
                key: k.clone(),
                old_value: v.clone(),
            }),
            (Some(lv), Some(rv)) if lv != rv => out.push(TreeDiff::Modified {
                key: k.clone(),
                old_value: lv.clone(),
                new_value: rv.clone(),
            }),
            _ => {}
        }
    }
    out
}

struct OracleMergeResult {
    merged: bool,
    data: BTreeMap<Vec<u8>, Vec<u8>>,
    conflict_keys: Vec<Vec<u8>>,
}

fn oracle_merge(
    base: &BTreeMap<Vec<u8>, Vec<u8>>,
    src: &BTreeMap<Vec<u8>, Vec<u8>>,
    dst: &BTreeMap<Vec<u8>, Vec<u8>>,
    policy: ConflictPolicy,
) -> OracleMergeResult {
    if src == dst || base == src {
        return OracleMergeResult {
            merged: true,
            data: dst.clone(),
            conflict_keys: Vec::new(),
        };
    }
    if base == dst {
        return OracleMergeResult {
            merged: true,
            data: src.clone(),
            conflict_keys: Vec::new(),
        };
    }

    let mut all_keys: Vec<&Vec<u8>> = base.keys().chain(src.keys()).chain(dst.keys()).collect();
    all_keys.sort();
    all_keys.dedup();

    let mut result = dst.clone();
    let mut conflicts = Vec::new();

    for k in all_keys {
        let bv = base.get(k);
        let sv = src.get(k);
        let dv = dst.get(k);
        if sv == bv {
            // Src didn't change this key.
            continue;
        }
        if dv == bv {
            // Only src changed this key -> apply cleanly.
            match sv {
                Some(v) => {
                    result.insert(k.clone(), v.clone());
                }
                None => {
                    result.remove(k);
                }
            }
        } else if sv == dv {
            // Convergent edit -> no conflict.
        } else {
            conflicts.push(k.clone());
            match policy {
                ConflictPolicy::AbortOnConflict => {}
                ConflictPolicy::SourceWins => match sv {
                    Some(v) => {
                        result.insert(k.clone(), v.clone());
                    }
                    None => {
                        result.remove(k);
                    }
                },
                ConflictPolicy::DestinationWins => {}
            }
        }
    }

    if policy == ConflictPolicy::AbortOnConflict && !conflicts.is_empty() {
        return OracleMergeResult {
            merged: false,
            data: dst.clone(),
            conflict_keys: conflicts,
        };
    }
    OracleMergeResult {
        merged: true,
        data: result,
        conflict_keys: conflicts,
    }
}

fn random_key(rng: &mut ChaCha8Rng) -> Vec<u8> {
    const NAMESPACES: [&str; 4] = ["doc", "mem", "run", "task"];
    let ns = NAMESPACES[rng.random_range(0..NAMESPACES.len())];
    let id: u16 = rng.random_range(0..96);
    format!("{ns}:{id:03}").into_bytes()
}

fn random_prefix(rng: &mut ChaCha8Rng) -> Vec<u8> {
    const PREFIXES: [&str; 6] = ["", "doc:", "doc:0", "mem:", "run:0", "task:"];
    PREFIXES[rng.random_range(0..PREFIXES.len())].as_bytes().to_vec()
}

fn random_value(rng: &mut ChaCha8Rng) -> Vec<u8> {
    let len = rng.random_range(0..=320);
    let mut v = vec![0u8; len];
    rng.fill(&mut v[..]);
    v
}

#[cfg(test)]
mod tests {
    use std::io;

    use super::*;
    use crate::vfs::{FaultAction, VfsOp};

    #[test]
    fn dst_12_seeds_plaintext_and_encrypted_over_60_crashes() {
        let mut total_crashes = 0usize;
        let mut total_steps = 0usize;

        for seed in 1..=12u64 {
            let encrypted = seed % 2 == 0;
            let report = run_dst_simulation(DstConfig {
                seed,
                steps: 110,
                encrypted,
                crashes: 6,
            })
            .unwrap_or_else(|e| panic!("DST failed on seed {seed} (encrypted={encrypted}): {e}"));

            assert_eq!(report.steps_executed, 110);
            assert!(
                report.crashes_simulated >= 5,
                "expected >= 5 crashes on seed {seed}, got {}",
                report.crashes_simulated
            );
            total_crashes += report.crashes_simulated;
            total_steps += report.steps_executed;
        }

        assert!(
            total_crashes >= 60,
            "expected >= 60 simulated crashes across 12 seeds, got {total_crashes}"
        );
        assert_eq!(total_steps, 12 * 110);
    }

    #[test]
    fn dst_injected_io_faults_and_crash_fork_preserve_committed_state() {
        let data_dir = Path::new("/fault-sim/store");
        let vfs = Arc::new(DeterministicVfs::with_durable_root("/fault-sim"));
        let key = EncryptionKey::generate().unwrap();
        let scope = Scope::new("tenant-fault", "engineer").unwrap();

        let eng = TofuEngine::open_with_vfs(
            data_dir,
            vfs.clone(),
            EngineConfig {
                durability: Durability::Strict,
                encryption_key: Some(key.clone()),
                block_cache_bytes: 256 * 1024,
                auto_maintenance: false,
            },
        )
        .unwrap();

        // Commit 50 baseline keys durably.
        let mut tx0 = eng.begin_tx(&scope, MAIN_BRANCH).unwrap();
        for i in 0..50u32 {
            tx0.put(format!("k:{i:03}"), format!("v:{i:03}"));
        }
        eng.commit_tx(tx0).unwrap();

        // Inject a ShortWrite during the next commit's write -> must return error,
        // and crashing immediately after MUST recover all 50 baseline keys cleanly!
        vfs.inject_next_fault(VfsOp::Write, FaultAction::ShortWrite(12));
        let mut tx_bad = eng.begin_tx(&scope, MAIN_BRANCH).unwrap();
        tx_bad.put(b"k:999".to_vec(), b"should-not-corrupt-store".to_vec());
        assert!(eng.commit_tx(tx_bad).is_err());

        // Inject ErrorBefore(StorageFull) on SyncData during another commit.
        vfs.inject_next_fault(
            VfsOp::SyncData,
            FaultAction::ErrorBefore(io::ErrorKind::StorageFull),
        );
        let mut tx_full = eng.begin_tx(&scope, MAIN_BRANCH).unwrap();
        tx_full.put(b"k:888".to_vec(), b"enospc".to_vec());
        assert!(eng.commit_tx(tx_full).is_err());

        drop(eng);

        // Power loss after injected faults -> offline verify + reopen MUST succeed!
        let crashed = Arc::new(vfs.crash_fork());
        TofuEngine::verify_offline_with_vfs(data_dir, crashed.clone(), Some(key.clone())).unwrap();

        let reopened = TofuEngine::open_with_vfs(
            data_dir,
            crashed,
            EngineConfig {
                durability: Durability::Strict,
                encryption_key: Some(key),
                block_cache_bytes: 256 * 1024,
                auto_maintenance: false,
            },
        )
        .unwrap();
        let snap = reopened.begin_read(&scope, MAIN_BRANCH).unwrap();
        for i in 0..50u32 {
            assert_eq!(
                snap.get(format!("k:{i:03}").as_bytes()).unwrap(),
                Some(format!("v:{i:03}").into_bytes())
            );
        }
        assert_eq!(snap.get(b"k:999").unwrap(), None);
        assert_eq!(snap.get(b"k:888").unwrap(), None);
    }
}
