//! Window-local liveness at materialization (R5-SP physical half, DB-5's
//! spec 3): a page staged and then superseded inside one WAL window is never
//! materialized. A synchronous-write store (the search projection's shape:
//! no write overlay, no rotation driver) rewrites one row many times inside
//! one window; the checkpoint that retires the window may materialize only
//! what the final root reaches, so its output cannot grow with the number of
//! superseded versions.
//!
//! # F-P1 — Problem, Decision, Alternatives (fixed 2026-12)
//!
//! **Problem.** `Engine::checkpoint` drained `BlockStore::pending_checkpoint_snapshot`
//! whole into `pack_staged_payloads`. The entity tree writes fresh COW pages
//! (`Tree::store` / `Tree::flush_leaf_frame` → `Engine::write_block_fresh_owned`
//! → `BlockStore::put_deferred`) and reports only what it wrote, so a page
//! staged at version `k` and replaced at `k + 1` stayed pending until the
//! window retired; the checkpoint then packed 63 dead leaves for a 64-version
//! window even though the bytes were already carried by the WAL frame and the
//! history segment that retires it.
//!
//! **Decision.** `AuthorityDatabase::checkpoint_wal_window` now runs
//! `Engine::drop_superseded_staged_payloads` before the checkpoint: with no
//! live snapshot pin and no backup anchor, it walks the live graph rooted at
//! the authority state root through the online collector's own mark walk
//! (`authority_gc_online::visit_live_graph_blocks`, which reads staged
//! payloads first and resolves blob manifests) and drops the staged payloads
//! that an active committed transaction names but no live root reaches. Only
//! committed-transaction IDs are candidates (an uncommitted prepared commit or
//! a foreign raw writer always materializes), engine metadata roots are
//! protected, and a failed walk drops nothing — the normal materialization
//! runs unchanged in every conservative case.
//!
//! **Alternatives rejected.** Per-write reference accounting in the COW page
//! writer (needs exact sharing accounting against pinned roots for every page
//! it replaces); leaving the amplification to the online collector (it runs
//! long after the window, so the durable footprint and the rotation fence still
//! pay for every superseded version); dropping staged pages by age alone
//! (version numbers do not prove unreachability, only the walk does).
use crate::authority::AuthorityDatabase;
use crate::entity::EntityKey;

/// Value stored at row version `version` (version 0 is the seed).
fn row_value(version: u32) -> Vec<u8> {
    let mut value = vec![0; 4096];
    value[..4].copy_from_slice(&version.to_be_bytes());
    value
}

/// Blocks and payload bytes one checkpoint materialized after `versions`
/// rewrites of the same row inside a single WAL window.
fn materialized_after_rewrites(versions: u32) -> (u64, u64) {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database.set_write_overlay_enabled(false);
    let catalogued = |database: &mut AuthorityDatabase| {
        let engine = database.engine_mut_for_test();
        let (blocks, bytes) = engine.payload_manifest.as_ref().map_or((0, 0), |manifest| {
            manifest
                .segments
                .iter()
                .fold((0u64, 0u64), |(blocks, bytes), segment| {
                    (
                        blocks + u64::from(segment.block_count),
                        bytes + segment.payload_bytes,
                    )
                })
        });
        let loose = engine.block_write_metrics();
        (blocks + loose.blocks_written, bytes + loose.bytes_written)
    };
    // A first window holds the row once, so every measured window starts
    // from the same materialized tree.
    let mut transaction = database.begin(7, 11).unwrap();
    let key = EntityKey::new(7, 11, "window_liveness", b"row").unwrap();
    database
        .entity_put(&mut transaction, key.clone(), row_value(0))
        .unwrap();
    database.commit(transaction).unwrap();
    database.checkpoint_wal_window().unwrap();
    let (blocks_before, bytes_before) = catalogued(&mut database);
    for version in 1..=versions {
        let mut transaction = database.begin(7, 11).unwrap();
        database
            .entity_put(&mut transaction, key.clone(), row_value(version))
            .unwrap();
        database.commit(transaction).unwrap();
    }
    database.checkpoint_wal_window().unwrap();
    let (blocks_after, bytes_after) = catalogued(&mut database);
    (blocks_after - blocks_before, bytes_after - bytes_before)
}

/// The failing-first equality (F-P1): a window that rewrote one row 64 times
/// materializes the same number of blocks as a window that rewrote it once —
/// the 63 superseded leaves never reach the payload catalog or loose storage,
/// because the WAL frame and the history segment that retires them already
/// carry their bytes. The byte total still counts that history record, which
/// must hold all 64 committed transactions, so it grows by that record alone
/// and never by the superseded 4 KiB payloads.
#[test]
fn a_staged_page_superseded_within_its_window_is_never_materialized() {
    let (one_blocks, one_bytes) = materialized_after_rewrites(1);
    let (many_blocks, many_bytes) = materialized_after_rewrites(64);
    eprintln!(
        "window_liveness_probe one_version_blocks={one_blocks} one_version_bytes={one_bytes} \
         sixty_four_versions_blocks={many_blocks} sixty_four_versions_bytes={many_bytes}"
    );
    assert_eq!(
        many_blocks, one_blocks,
        "a window that superseded 63 versions of a row materialized them"
    );
    assert!(
        many_bytes < one_bytes + 63 * 4096,
        "a window that superseded 63 4 KiB versions materialized their payload bytes"
    );
}

/// Liveness invariant that must hold alongside the drop: retiring a window
/// whose rows were rewritten 64 times leaves a self-contained materialized
/// store. Reopening from the checkpointed directory alone (the retired WAL
/// bytes are never replayed) resolves the window's final row, so dropping the
/// superseded staged pages never weakens durability of what the final root
/// reaches.
#[test]
fn superseded_window_versions_stay_recoverable_after_checkpoint_and_reopen() {
    let directory = tempfile::tempdir().unwrap();
    let key = EntityKey::new(7, 11, "window_liveness", b"row").unwrap();
    {
        let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
        database.set_write_overlay_enabled(false);
        let mut transaction = database.begin(7, 11).unwrap();
        database
            .entity_put(&mut transaction, key.clone(), row_value(0))
            .unwrap();
        database.commit(transaction).unwrap();
        database.checkpoint_wal_window().unwrap();
        for version in 1..=64_u32 {
            let mut transaction = database.begin(7, 11).unwrap();
            database
                .entity_put(&mut transaction, key.clone(), row_value(version))
                .unwrap();
            database.commit(transaction).unwrap();
        }
        database.checkpoint_wal_window().unwrap();
    }
    let database = AuthorityDatabase::open(directory.path()).unwrap();
    let mut transaction = database.begin(7, 11).unwrap();
    assert_eq!(
        database.entity_get(&mut transaction, &key).unwrap(),
        Some(row_value(64)),
        "the checkpointed window's final row must reopen without WAL replay"
    );
}
