//! Keep this specification in its own process. Durability counters are global.
use std::{io, path::Path, sync::Arc};

use tofu_db::{
    engine::{BatchTransaction, Engine},
    fsync_stats,
    vfs::{DeterministicVfs, FaultAction, FaultRule, Vfs},
    wal::{ActiveLog, WalBarrierDriver, MAX_WAL_FLUSH_INTERVAL},
};

#[test]
fn every_wal_submission_counts_once_across_commit_paths_and_failures() -> io::Result<()> {
    let vfs = Arc::new(DeterministicVfs::new(None));
    let dir = Path::new("/data");
    vfs.create_dir(dir)?;
    vfs.sync_directory(Path::new("/"))?;
    let mut engine = Engine::initialize_with_vfs(dir, vfs.clone())?;
    let initial = fsync_stats::counters().wal_append;
    let attempts = || fsync_stats::counters().wal_append - initial;

    engine.commit(b"plain")?;
    assert_eq!(attempts(), 1);
    engine.commit_references(b"references", &[])?;
    assert_eq!(attempts(), 2);
    assert!(engine.commit_batch(&[]).is_err());
    assert_eq!(attempts(), 2, "rejected before WAL submission");
    let group = [b"first".to_vec(), b"second".to_vec()].map(|inline_payload| BatchTransaction {
        inline_payload,
        block_payloads: Vec::new(),
    });
    let results = engine.commit_batch(&group)?;
    assert_eq!(results.last().unwrap().sequence, 4);
    assert_eq!(attempts(), 3, "one submission for a durability group");

    let (barrier, driver) = WalBarrierDriver::start_with_write_buffer(
        vfs.clone(),
        engine.wal_path()?,
        MAX_WAL_FLUSH_INTERVAL,
        1,
    )?;
    engine.attach_wal_barrier(&barrier)?;
    engine.commit_batch(&group)?;
    engine.commit_references(b"queued", &[])?;
    driver.stop_and_join()?;
    assert_eq!(barrier.write_buffer_metrics()["writtenFrames"], 3);
    assert_eq!(attempts(), 5, "the barrier worker does not count again");
    drop(engine);

    let mut log = ActiveLog::open_with_vfs(dir, vfs.clone())?;
    vfs.arm_fault(Some(FaultRule {
        operation_number: 1,
        action: FaultAction::ErrorBefore(io::ErrorKind::PermissionDenied),
    }))?;
    let error = log.append(8, [0; 32], b"refused").unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    assert_eq!(attempts(), 6, "a refused write is still an attempt");
    Ok(())
}
