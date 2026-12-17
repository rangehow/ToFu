//! Embedded binary KV with one writer and a stable, independently pinned reader.
//! Run with cargo run --locked --offline -p tofu-db --no-default-features --example embedded_kv
use std::{io, ops::ControlFlow};
use tofu_db::entity::{EntityDatabase, EntityKey, ScanDirection};

fn main() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("warehouse");
    let mut db = EntityDatabase::initialize(&path)?;
    let (tenant, owner) = (1, 7);
    let sku = |id| EntityKey::new(tenant, owner, "stock", &[0xff, id]);

    let mut batch = db.begin(tenant, owner)?;
    db.put(&mut batch, sku(1)?, 30u32.to_be_bytes().to_vec())?;
    db.put(&mut batch, sku(2)?, 45u32.to_be_bytes().to_vec())?;
    db.commit(batch)?;

    let snapshot = db.begin_read(tenant, owner)?;
    let mut sale = db.begin(tenant, owner)?;
    let count = db
        .get_with(&mut sale, &sku(1)?, |value| {
            value
                .and_then(|v| v.try_into().ok())
                .map(u32::from_be_bytes)
        })?
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing or malformed stock"))?;
    db.put(
        &mut sale,
        sku(1)?,
        count
            .checked_sub(1)
            .ok_or_else(|| io::Error::other("out of stock"))?
            .to_be_bytes()
            .to_vec(),
    )?;
    db.commit(sale)?;

    // Explicit maintenance bounds replay on reopen. The pre-sale snapshot
    // remains readable after the committed pages move into indexed history.
    db.checkpoint()?;
    assert_eq!(db.writer_engine_mut()?.wal_len(), 0);
    let mut seen = 0;
    snapshot.scan_prefix(
        &db,
        "stock",
        &[0xff],
        ScanDirection::Forward,
        |key, value| {
            let bytes = value
                .try_into()
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "malformed count"))?;
            println!("SKU {key:?} had {} units", u32::from_be_bytes(bytes));
            seen += 1;
            Ok(ControlFlow::Continue(()))
        },
    )?;
    assert_eq!(seen, 2);
    assert_eq!(
        snapshot.get(&db, &sku(1)?)?,
        Some(30u32.to_be_bytes().to_vec())
    );
    drop(snapshot);
    drop(db);

    let db = EntityDatabase::open(&path)?;
    let current = db.begin_read(tenant, owner)?;
    assert_eq!(
        current.get(&db, &sku(1)?)?,
        Some(29u32.to_be_bytes().to_vec())
    );
    Ok(())
}
