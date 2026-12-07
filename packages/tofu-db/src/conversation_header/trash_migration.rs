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
}
