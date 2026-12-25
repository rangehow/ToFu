//! Cached bytes need live publication and source health, but no physical pin.
use super::*;
#[test]
fn query_result_cache_publication_health_and_generation_are_nonblocking() {
    let directory = tempfile::tempdir().unwrap();
    let mut writer = EntityDatabase::initialize(directory.path()).unwrap();
    let view = writer.enable_published_queries().unwrap();
    assert_eq!(
        view.with_healthy_current_snapshot(|snapshot| snapshot),
        Some(writer.current_snapshot())
    );
    let held = view.state.write().unwrap();
    assert!(view.with_healthy_current_snapshot(|_| ()).is_none());
    drop(held);
    writer
        .writer_engine()
        .unwrap()
        .restart_flag()
        .store(true, Ordering::Release);
    assert!(view.with_healthy_current_snapshot(|_| ()).is_none());
    writer
        .writer_engine()
        .unwrap()
        .restart_flag()
        .store(false, Ordering::Release);
    assert!(view.with_healthy_current_snapshot(|_| ()).is_some());
    let old = writer.current_snapshot();
    let mut tx = writer.begin(7, 11).unwrap();
    writer
        .put(
            &mut tx,
            crate::entity::EntityKey::new(7, 11, "health", b"k").unwrap(),
            b"bytes".to_vec(),
        )
        .unwrap();
    writer.commit(tx).unwrap();
    let current = view
        .with_healthy_current_snapshot(|snapshot| snapshot)
        .unwrap();
    assert_ne!(old, current);
    assert_eq!(current, writer.current_snapshot());
    writer.merge_overlay_fully().unwrap();
    assert_eq!(
        view.with_healthy_current_snapshot(|snapshot| snapshot),
        Some(writer.current_snapshot())
    );
    assert_eq!(writer.snapshot_pin_metrics().unwrap().active_handles, 0);
    view.poison_for_test();
    assert!(view.with_healthy_current_snapshot(|_| ()).is_none());
}

#[test]
fn cache_only_query_releases_publication_rwlock_before_executing_closure() {
    use std::sync::mpsc;
    use std::time::Duration;

    let directory = tempfile::tempdir().unwrap();
    let mut writer = EntityDatabase::initialize(directory.path()).unwrap();
    let view = writer.enable_published_queries().unwrap();

    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let view_reader = Arc::clone(&view);
    let reader = std::thread::spawn(move || {
        view_reader.with_healthy_cache_only(|snapshot, _db| {
            entered_tx.send(snapshot).unwrap();
            release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            Some(())
        })
    });

    let captured = entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(captured, writer.current_snapshot());

    // Writer commit calls `PublishedEntityReads::publish()` (`self.state.write()`);
    // it must succeed immediately while the cache-only reader closure is still active!
    let (pub_tx, pub_rx) = mpsc::channel();
    let mut tx = writer.begin(7, 11).unwrap();
    writer
        .put(
            &mut tx,
            crate::entity::EntityKey::new(7, 11, "health", b"nonblocking").unwrap(),
            b"value".to_vec(),
        )
        .unwrap();
    writer.commit(tx).unwrap();
    pub_tx.send(()).unwrap();
    pub_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("writer publish must not block behind cache-only query closure");

    release_tx.send(()).unwrap();
    assert_eq!(reader.join().unwrap(), Some(()));
}
