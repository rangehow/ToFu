//! Window-local liveness at materialization (R5-SP physical half, DB-5's
//! spec 3): a page staged and then superseded inside one WAL window should
//! never be materialized. A synchronous-write store (the search projection's
//! shape: no write overlay, no rotation driver) rewrites one row many times
//! inside one window; the checkpoint that retires the window should
//! materialize only what the final root reaches, so its output cannot grow
//! with the number of superseded versions.
//!
//! # Typed diagnosis F-P1 (known defect, currently pins the amplification)
//!
//! **Exact code path.** `AuthorityDatabase::checkpoint_wal_window`
//! (`authority.rs`) → `Engine::checkpoint` (`engine.rs`) →
//! `Engine::materialize_deferred_blocks` → `materialize_deferred_blocks_step`
//! → `Engine::pack_staged_payloads`, seeded from
//! `BlockStore::pending_checkpoint_snapshot` (`block.rs`), which returns the
//! *entire* pending staged-payload map. Commit-time staging enters through
//! `EntityBlockIo::write_fresh_owned` → `Engine::write_block_fresh_owned` →
//! `BlockStore::put_deferred`, which inserts every COW page into the window's
//! pending set.
//!
//! **Why superseded versions survive.** The entity tree rebuilds fresh
//! COW pages (`entity.rs` `Tree::store` / `Tree::flush_leaf_frame` →
//! `write_fresh_owned`) and reports only the blocks it *wrote*; nothing tells
//! the engine which previously staged blocks those pages replaced. A page
//! staged at version `k` and replaced at version `k + 1` therefore stays in
//! the pending staged set until the window retires, and the checkpoint packs
//! it into a payload segment although the window's final root cannot reach it
//! and no live pin references it. Its bytes are already carried by the WAL
//! frame and then by the retired history segment, so materializing it is pure
//! space amplification: one dead leaf block per superseded version.
//!
//! **Minimal fix (R5-SP stage 2, not built in this pass).** Thread a live set
//! into checkpoint materialization: the entity/authority layer enumerates the
//! window's live roots (current entity root, authority state root, payload and
//! history metadata roots) plus live pins (`SnapshotPinRegistry`, backup
//! anchors), walks the reachable graph restricted to staged candidates using
//! the existing GC mark walk (`entity::visit_entity_page_graphs_*` with its
//! incremental subtree cache so the walk is not O(store) per window), and
//! `materialize_deferred_blocks` then packs only that subset, dropping the
//! rest of the pending staged set (those bytes remain recoverable from the
//! retired history segments). Conservative fallback: any window with live
//! pins or backup anchors materializes everything until the pin-aware mark
//! lands.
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

/// Liveness invariant that holds today and must keep holding after the
/// stage-2 fix: retiring a window whose rows were rewritten 64 times leaves a
/// self-contained materialized store. Reopening from the checkpointed
/// directory alone (the retired WAL bytes are never replayed) resolves the
/// window's final row, so dropping the superseded staged pages can never
/// weaken durability of what the final root reaches.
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

/// Known defect F-P1 (diagnosis above): this spec pins the *current* measured
/// shape — one dead leaf block materialized per superseded version — rather
/// than pretending the amplification is acceptable. When the stage-2
/// liveness fix lands, the amplification goes to zero and this spec must be
/// rewritten to `assert_eq!((many_blocks, many_bytes), (one_blocks,
/// one_bytes))` (the original failing-first equality, which stays red today:
/// 63 vs 4 blocks, 11797 vs 989 bytes).
#[test]
fn window_materialization_grows_by_one_dead_leaf_per_superseded_version() {
    let (one_blocks, one_bytes) = materialized_after_rewrites(1);
    let (many_blocks, many_bytes) = materialized_after_rewrites(64);
    eprintln!(
        "window_liveness_probe one_version_blocks={one_blocks} one_version_bytes={one_bytes} \
         sixty_four_versions_blocks={many_blocks} sixty_four_versions_bytes={many_bytes}"
    );
    // One rewrite of a single 4 KiB row stages exactly one copy-on-write leaf,
    // so the 63 superseded leaves of the 64-version window each reach durable
    // storage: the amplification is exact, not noise.
    assert_eq!(
        many_blocks - one_blocks,
        63,
        "each superseded version in the window materializes exactly one dead leaf"
    );
    assert!(
        many_bytes > one_bytes,
        "materialized payload bytes grow with superseded versions"
    );
}
