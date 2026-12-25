use super::*;
use std::sync::{mpsc, Arc};

fn writer() -> (
    tempfile::TempDir,
    Mutex<AuthorityDatabase>,
    crate::authority::PublishedQueryView,
) {
    let directory = tempfile::tempdir().unwrap();
    let mut authority = AuthorityDatabase::initialize(directory.path()).unwrap();
    let mut tx = authority.begin(7, 11).unwrap();
    authority
        .entity_put(
            &mut tx,
            crate::entity::EntityKey::new(7, 11, "published", b"k").unwrap(),
            b"old".to_vec(),
        )
        .unwrap();
    authority.commit(tx).unwrap();
    let view = authority.enable_published_queries().unwrap();
    (directory, Mutex::new(authority), view)
}

#[test]
fn published_query_acquires_while_writer_fifo_and_authority_are_held() {
    let (_directory, database, view) = writer();
    let gate = crate::authority_admission::AuthorityAdmission::default();
    let crate::authority_admission::Admission::Entered(_permit) = gate
        .acquire(Instant::now() + Duration::from_secs(5), &mut || true)
        .unwrap()
    else {
        panic!()
    };
    let _writer_guard = database.lock().unwrap();
    thread::scope(|scope| {
        let (tx, rx) = mpsc::channel();
        let database = &database;
        let gate = &gate;
        let view = &view;
        scope.spawn(move || {
            let result =
                build_query_replica_until(database, 100, &mut || true, gate, Some(view)).unwrap();
            tx.send(matches!(result, ReadReplicaAcquisition::Built(_)))
                .unwrap();
        });
        assert!(rx.recv_timeout(Duration::from_secs(2)).unwrap());
    });
}

#[test]
fn published_queries_start_with_all_old_readers_and_writer_guards_retained() {
    let (_directory, database, view) = writer();
    let gate = crate::authority_admission::AuthorityAdmission::default();
    let readers: Vec<_> = (0..512)
        .map(|_| view.try_build().unwrap().unwrap())
        .collect();
    assert!(matches!(
        build_query_replica_until(&database, 0, &mut || true, &gate, Some(&view)).unwrap(),
        ReadReplicaAcquisition::DeadlineElapsed
    ));
    assert!(matches!(
        build_query_replica_until(&database, 1000, &mut || false, &gate, Some(&view)).unwrap(),
        ReadReplicaAcquisition::ConnectionClosed
    ));
    let crate::authority_admission::Admission::Entered(_permit) = gate
        .acquire(Instant::now() + Duration::from_secs(5), &mut || true)
        .unwrap()
    else {
        panic!()
    };
    let _authority = database.lock().unwrap();
    thread::scope(|scope| {
        let (sender, receiver) = mpsc::channel();
        for _ in 0..32 {
            let sender = sender.clone();
            let database = &database;
            let gate = &gate;
            let view = &view;
            scope.spawn(move || {
                let result =
                    build_query_replica_until(database, 1000, &mut || true, gate, Some(view))
                        .unwrap();
                sender
                    .send(matches!(result, ReadReplicaAcquisition::Built(_)))
                    .unwrap();
            });
        }
        for _ in 0..32 {
            assert!(receiver.recv_timeout(Duration::from_secs(5)).unwrap());
        }
    });
    drop(_authority);
    drop(readers);
}

#[test]
fn published_query_does_not_bypass_poisoned_authority() {
    let (_directory, database, view) = writer();
    let database = Arc::new(database);
    let other = Arc::clone(&database);
    assert!(thread::spawn(move || {
        let _guard = other.lock().unwrap();
        panic!("authority poison");
    })
    .join()
    .is_err());
    let gate = crate::authority_admission::AuthorityAdmission::default();
    assert_eq!(
        build_query_replica_until(&database, 100, &mut || true, &gate, Some(&view))
            .err()
            .unwrap()
            .to_string(),
        "storage.v2 authority mutex is poisoned"
    );
}

#[test]
fn authority_capture_preserves_deadline_and_connection_close_without_leaking_roots() {
    for connection_closes in [true, false] {
        let directory = tempfile::tempdir().unwrap();
        let mut authority = AuthorityDatabase::initialize(directory.path()).unwrap();
        let view = authority.enable_published_queries().unwrap();
        let database = Mutex::new(authority);
        let held = database.lock().unwrap();
        let admission = crate::authority_admission::AuthorityAdmission::default();
        let mut probes = 0;
        let started = Instant::now();
        let outcome = build_replica_until(
            &database,
            20,
            &mut || {
                probes += 1;
                !connection_closes || probes == 1
            },
            &admission,
            ReplicaPurpose::Preparation,
            None,
        )
        .unwrap();
        if connection_closes {
            assert!(matches!(outcome, ReplicaBuildOutcome::ConnectionClosed));
        } else {
            assert!(matches!(outcome, ReplicaBuildOutcome::DeadlineElapsed));
        }
        assert!(started.elapsed() < Duration::from_secs(1));
        // With an active PublishedQueryView, Preparation captures lock-free even while
        // the authority mutex is held, and releases its pin cleanly on drop.
        let lock_free = build_replica_until(
            &database,
            20,
            &mut || true,
            &admission,
            ReplicaPurpose::Preparation,
            Some(&view),
        )
        .unwrap();
        assert!(matches!(lock_free, ReplicaBuildOutcome::Built(_)));
        drop(lock_free);
        drop(held);
        assert_eq!(
            database
                .lock()
                .unwrap()
                .snapshot_pin_metrics()
                .unwrap()
                .active_handles,
            0
        );
        assert!(view.try_build().unwrap().is_ok());
    }
}

#[test]
fn snapshot_capture_keeps_authority_poison_visible_with_many_live_readers() {
    let directory = tempfile::tempdir().unwrap();
    let mut authority = AuthorityDatabase::initialize(directory.path()).unwrap();
    let view = authority.enable_published_queries().unwrap();
    let readers: Vec<_> = (0..512)
        .map(|_| view.try_build().unwrap().unwrap())
        .collect();
    let database = Arc::new(Mutex::new(authority));
    let poison = Arc::clone(&database);
    assert!(std::thread::spawn(move || {
        let _guard = poison.lock().unwrap();
        panic!("intentional authority poison");
    })
    .join()
    .is_err());
    let admission = crate::authority_admission::AuthorityAdmission::default();
    for purpose in [ReplicaPurpose::Preparation, ReplicaPurpose::Query] {
        let result = build_replica_until(
            &database,
            1000,
            &mut || true,
            &admission,
            purpose,
            Some(&view),
        );
        let error = match result {
            Err(error) => error,
            Ok(_) => panic!("authority poison was hidden"),
        };
        assert_eq!(error.kind(), io::ErrorKind::Other);
        assert_eq!(error.to_string(), "storage.v2 authority mutex is poisoned");
    }
    drop(readers);
}

#[test]
fn cache_only_miss_maps_to_typed_internal_variant_never_conflict() {
    let err = crate::entity::cache_only_miss();
    assert!(crate::entity::is_cache_only_miss(&err));
    let mapped = crate::semantic_executor::map_storage_error(err);
    assert_eq!(mapped, SemanticExecutionError::CacheOnlyMiss);
    assert_ne!(mapped.code(), "database_conflict");
}
