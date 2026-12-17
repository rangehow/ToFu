//! Startup guard refusing to serve an authority with an incomplete offline
//! trash-migration staging capsule.
use super::*;
use crate::generated_tofudb_ir::MIGRATION_TRASH_STAGE_NAMESPACE;

fn stage_key(tx: &AuthorityTransaction) -> io::Result<EntityKey> {
    key(
        tx.tenant_id(),
        tx.owner_user_id(),
        MIGRATION_TRASH_STAGE_NAMESPACE,
        b"pending",
    )
}

pub(crate) fn require_no_pending(
    db: &AuthorityDatabase,
    tenant: u64,
    owner: u64,
) -> io::Result<()> {
    let mut tx = db.begin_with_identity_claim_scopes(tenant, owner)?;
    let pending_key = stage_key(&tx)?;
    if db.entity_get(&mut tx, &pending_key)?.is_some() {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "offline trash migration is incomplete; resume import before serving",
        ));
    }
    Ok(())
}

/// Best-effort shutdown helper that records the entity B+Tree page IDs along
/// `require_no_pending`'s descent path for `(tenant, owner)` so `save_read_hints`
/// keeps them pinned at the newest end of `payload-read-hints.cache`. Never
/// performs a full-catalog scan when `CatalogLocationTable` is absent.
pub(crate) fn record_pending_check_page_hints(db: &AuthorityDatabase, tenant: u64, owner: u64) {
    let Some(root) = db
        .writer_engine()
        .ok()
        .and_then(|engine| engine.state().authority_state_root.flatten())
    else {
        return;
    };
    let Ok(pending_key) = key(tenant, owner, MIGRATION_TRASH_STAGE_NAMESPACE, b"pending") else {
        return;
    };
    let blocks = db.block_store_shared();
    struct RecordingIo<'a> {
        blocks: &'a crate::block::BlockStore,
        visited: std::sync::Mutex<Vec<crate::block::BlockId>>,
    }
    impl crate::entity::EntityBlockIo for RecordingIo<'_> {
        fn read_verified(&self, id: crate::block::BlockId) -> io::Result<std::sync::Arc<Vec<u8>>> {
            if let Ok(mut visited) = self.visited.lock() {
                visited.push(id);
            }
            self.blocks.get_without_catalog_scan(id)
        }
        fn write_fresh(&self, _: &[u8]) -> io::Result<crate::block::BlockId> {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "read-only shutdown hint trace",
            ))
        }
        fn write_fresh_owned(&self, _: Vec<u8>) -> io::Result<crate::block::BlockId> {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "read-only shutdown hint trace",
            ))
        }
    }
    let recorder = RecordingIo {
        blocks: &blocks,
        visited: std::sync::Mutex::new(Vec::new()),
    };
    let tree = crate::entity::Tree {
        backend: &recorder,
        page_cache: None,
    };
    let _ = tree.get(Some(root), pending_key.encoded());
    if let Ok(visited) = recorder.visited.into_inner() {
        blocks.note_boot_priority_blocks(&visited);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn require_no_pending_blocks_when_stage_marker_is_present() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = AuthorityDatabase::initialize(dir.path()).unwrap();
        require_no_pending(&db, 7, 11).unwrap();
        let mut tx = db.begin_with_identity_claim_scopes(7, 11).unwrap();
        let pending = stage_key(&tx).unwrap();
        db.entity_put(&mut tx, pending.clone(), b"{}".to_vec())
            .unwrap();
        db.commit(tx).unwrap();
        assert_eq!(
            require_no_pending(&db, 7, 11).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        require_no_pending(&db, 7, 12).unwrap();
        let mut tx = db.begin_with_identity_claim_scopes(7, 11).unwrap();
        db.entity_delete(&mut tx, pending).unwrap();
        db.commit(tx).unwrap();
        require_no_pending(&db, 7, 11).unwrap();
    }

    #[test]
    fn record_pending_check_page_hints_avoids_cold_catalog_scans_on_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = AuthorityDatabase::initialize(dir.path()).unwrap();
        // Insert enough entities to produce a multi-page B+Tree (internal + leaves).
        let mut tx = db.begin_with_identity_claim_scopes(7, 11).unwrap();
        let value = vec![0xab_u8; 512];
        for index in 0..120_u32 {
            let entry_key = key(7, 11, "seed_items", format!("k-{index:04}").as_bytes()).unwrap();
            db.entity_put(&mut tx, entry_key, value.clone()).unwrap();
        }
        db.commit(tx).unwrap();
        db.checkpoint_for_test().unwrap();

        let blocks = db.block_store_shared();
        blocks.flush_pending().unwrap();
        let pack_loose = |db: &mut AuthorityDatabase, blocks: &crate::block::BlockStore| -> bool {
            let loose_ids = blocks.list_block_ids(4096).unwrap();
            let manifest_id = db
                .writer_engine()
                .unwrap()
                .state()
                .payload_manifest_block_id;
            let history_id = db
                .writer_engine()
                .unwrap()
                .state()
                .history_manifest_block_id;
            let packable: Vec<_> = loose_ids
                .into_iter()
                .filter(|id| Some(*id) != manifest_id && Some(*id) != history_id)
                .collect();
            if packable.is_empty() {
                return false;
            }
            db.compact_payload_blocks_for_test(&packable).is_ok()
        };
        assert!(
            pack_loose(&mut db, &blocks),
            "initial entity tree pages must compact into a payload segment"
        );
        // Restrict hint capacity to 16 entries and flush with 8 distractor segments
        // of 24 blocks each so the initial entity tree pages would be evicted from
        // FIFO read_hints without shutdown priority seeding.
        const HINT_CAPACITY: usize = 16;
        const BUDGET: usize = HINT_CAPACITY * 192 * 16 * 8;
        blocks.set_segment_index_cache_bytes(BUDGET).unwrap();
        for seg in 0..8_u32 {
            let payloads: Vec<Vec<u8>> = (0..24_u32)
                .map(|item| format!("distractor-segment-{seg}-item-{item}").into_bytes())
                .collect();
            for payload in &payloads {
                blocks.put_loose(payload).unwrap();
            }
            let ids: Vec<_> = payloads
                .iter()
                .map(|payload| crate::block::BlockId::for_payload(payload))
                .collect();
            db.compact_payload_blocks_for_test(&ids).unwrap();
        }
        assert!(db.payload_segment_count_for_test() >= 8);
        assert!(blocks.publish_first_catalog_locations(|| Ok(())).unwrap());
        record_pending_check_page_hints(&db, 7, 11);
        drop(db);

        let reopened = AuthorityDatabase::open(dir.path()).unwrap();
        let reopened_blocks = reopened.block_store_shared();
        reopened_blocks
            .set_segment_index_cache_bytes(BUDGET)
            .unwrap();
        assert!(reopened_blocks
            .published_catalog_locations_for_test()
            .is_none());
        assert!(!reopened_blocks.packed_filter_state_for_test().0);
        let segment_count = reopened.payload_segment_count_for_test();
        assert!(segment_count >= 8);
        crate::payload_segment::read_path_counters::take();
        crate::payload_segment::read_path_counters::take_index_work();
        require_no_pending(&reopened, 7, 11).unwrap();
        let (witness_checks, _) = crate::payload_segment::read_path_counters::take();
        let (index_reads, _, _) = crate::payload_segment::read_path_counters::take_index_work();
        assert!(
            witness_checks < segment_count as u64 && index_reads <= 4,
            "expected require_no_pending to hit seeded hints without scanning catalog \
             (witness_checks={witness_checks}, segments={segment_count}, index_reads={index_reads})"
        );
    }
}
