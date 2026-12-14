use std::collections::BTreeMap;

use super::*;
use crate::entity::EntityKey;
use crate::logical_outbox::{LogicalOutboxCapture, SealedLogicalOutboxRecord};
use crate::outbox_multi_sink::{
    MultiplexedEngineLogicalOutboxSink, MultiplexedEngineLogicalOutboxSinkConfig,
};
use crate::outbox_publisher::{DurableLogicalOutboxReceipt, LogicalOutboxPublishBudget};
use crate::outbox_sink::EngineLogicalOutboxSink;
use crate::outbox_worker::LogicalOutboxWorkerConfig;
use crate::vfs::{DeterministicVfs, FaultAction, FaultRule, Vfs};

struct ProbeSink {
    authority: Arc<Mutex<AuthorityDatabase>>,
    durable: BTreeMap<(u64, u64, u64), [u8; 32]>,
    append_order: Vec<LogicalOutboxOwnerScope>,
    append_calls: usize,
    lose_first_response: bool,
    retryable_failure_owner: Option<u64>,
}

impl LogicalOutboxSink for ProbeSink {
    fn append_durable(
        &mut self,
        record: &SealedLogicalOutboxRecord,
    ) -> io::Result<DurableLogicalOutboxReceipt> {
        assert_eq!(thread::current().name(), Some("tofu-db-outbox-worker"));
        assert!(
            self.authority.try_lock().is_ok(),
            "sink I/O ran while the authority mutex was held"
        );
        self.append_calls += 1;
        let scope = LogicalOutboxOwnerScope {
            tenant_id: record.identity.tenant_id,
            owner_user_id: record.identity.owner_user_id,
        };
        self.append_order.push(scope);
        if self.retryable_failure_owner == Some(record.identity.owner_user_id) {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "simulated owner-local retryable failure",
            ));
        }
        let key = (
            record.identity.tenant_id,
            record.identity.owner_user_id,
            record.identity.sequence,
        );
        match self.durable.get(&key) {
            Some(event_id) if event_id != &record.event_id => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "durable event identity differs",
                ));
            }
            Some(_) => {}
            None => {
                self.durable.insert(key, record.event_id);
                if self.lose_first_response {
                    self.lose_first_response = false;
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "simulated lost sink response",
                    ));
                }
            }
        }
        Ok(DurableLogicalOutboxReceipt {
            tenant_id: record.identity.tenant_id,
            owner_user_id: record.identity.owner_user_id,
            sequence: record.identity.sequence,
            event_id: record.event_id,
        })
    }
}

fn commit_outbox_scope(
    database: &mut AuthorityDatabase,
    tenant_id: u64,
    owner_user_id: u64,
    ordinal: u8,
) {
    let mut transaction = database.begin(tenant_id, owner_user_id).unwrap();
    database
        .entity_put(
            &mut transaction,
            EntityKey::new(tenant_id, owner_user_id, "relay-test", &[ordinal]).unwrap(),
            vec![ordinal],
        )
        .unwrap();
    database
        .logical_outbox_capture(
            &mut transaction,
            LogicalOutboxCapture {
                schema_version: 57,
                registry_version: 37,
                operation: "artifact.create".to_owned(),
                request_id: format!("request-{ordinal}"),
                request_digest: [ordinal; 32],
                command_id: Some(format!("command-{ordinal}")),
                committed_at_ms: 4_000 + u64::from(ordinal),
                clear_payload: vec![ordinal; 512],
            },
        )
        .unwrap();
    database.commit(transaction).unwrap();
}

fn commit_outbox(database: &mut AuthorityDatabase, ordinal: u8) {
    commit_outbox_scope(database, 7, 11, ordinal);
}

fn start_relay(
    authority: Arc<Mutex<AuthorityDatabase>>,
    lose_first_response: bool,
) -> LogicalOutboxRelay<ProbeSink> {
    let sink = ProbeSink {
        authority: Arc::clone(&authority),
        durable: BTreeMap::new(),
        append_order: Vec::new(),
        append_calls: 0,
        lose_first_response,
        retryable_failure_owner: None,
    };
    let worker = LogicalOutboxWorker::start(
        sink,
        LogicalOutboxWorkerConfig {
            publish_budget: LogicalOutboxPublishBudget::new(16, 8 * 1024 * 1024).unwrap(),
        },
    )
    .unwrap();
    LogicalOutboxRelay::start(
        authority,
        worker,
        7,
        11,
        LogicalOutboxRelayConfig {
            poll_interval: Duration::from_millis(5),
            operation_timeout: Duration::from_secs(1),
        },
    )
    .unwrap()
}

fn wait_for_acknowledgements<S: LogicalOutboxSink + 'static>(
    relay: &LogicalOutboxRelay<S>,
    count: u64,
) {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let metrics = relay.metrics();
        if metrics.acknowledged_records == count {
            return;
        }
        assert!(
            !metrics.terminal,
            "relay stopped: {:?}",
            relay.terminal_error()
        );
        assert!(
            Instant::now() < deadline,
            "relay did not drain {count} records: {metrics:?}"
        );
        thread::sleep(Duration::from_millis(5));
    }
}

fn simulated_authority() -> (Arc<Mutex<AuthorityDatabase>>, Arc<DeterministicVfs>) {
    let vfs = Arc::new(DeterministicVfs::new(None));
    vfs.create_dir(std::path::Path::new("/data")).unwrap();
    vfs.sync_directory(std::path::Path::new("/")).unwrap();
    vfs.arm_fault(None).unwrap();
    let mut database =
        AuthorityDatabase::initialize_with_vfs(std::path::Path::new("/data"), vfs.clone()).unwrap();
    database
        .configure_logical_outbox(&[43; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    commit_outbox(&mut database, 1);
    vfs.arm_fault(None).unwrap();
    (Arc::new(Mutex::new(database)), vfs)
}

fn wait_for_relay_outcome<S: LogicalOutboxSink + 'static>(relay: &LogicalOutboxRelay<S>) {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let metrics = relay.metrics();
        if metrics.acknowledged_records == 1 || metrics.terminal {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "relay produced no terminal outcome"
        );
        thread::sleep(Duration::from_millis(2));
    }
}

fn relay_test_vfs(path: &std::path::Path) -> Arc<DeterministicVfs> {
    // The two-second guard detects a stuck relay, not host fsync latency.
    // Keep actual engine commits and durable reopen on the deterministic
    // VFS. outbox_sink/outbox_multi_sink retain real-filesystem reopen tests.
    let vfs = Arc::new(DeterministicVfs::new(None));
    vfs.create_dir(path).unwrap();
    vfs.sync_directory(std::path::Path::new("/")).unwrap();
    vfs
}

fn relay_test_authority(seed: u8) -> (AuthorityDatabase, Arc<DeterministicVfs>) {
    let path = std::path::Path::new("/authority");
    let vfs = relay_test_vfs(path);
    let mut database = AuthorityDatabase::initialize_with_vfs(path, vfs.clone()).unwrap();
    database
        .configure_logical_outbox(&[seed; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    (database, vfs)
}

#[test]
fn relay_automatically_publishes_and_acknowledges_without_holding_authority() {
    let (mut database, _) = relay_test_authority(41);
    for ordinal in 1..=3 {
        commit_outbox(&mut database, ordinal);
    }
    let authority = Arc::new(Mutex::new(database));
    let relay = start_relay(Arc::clone(&authority), false);
    relay.notify_new_work();
    wait_for_acknowledgements(&relay, 3);
    let (sink, publisher, worker, metrics) = relay
        .shutdown_until(Instant::now() + Duration::from_secs(1))
        .unwrap();
    assert_eq!(sink.durable.len(), 3);
    assert_eq!(sink.append_calls, 3);
    assert_eq!(publisher.published_records, 3);
    assert_eq!(worker.completed_batches, 1);
    assert_eq!(metrics.published_records, 3);
    assert_eq!(metrics.acknowledged_records, 3);
    assert_eq!(metrics.retryable_failures, 0);
    assert!(!metrics.terminal);
}

#[test]
fn one_bounded_worker_round_robins_hot_and_quiet_owner_scopes() {
    let (mut database, _) = relay_test_authority(45);
    for ordinal in 1..=4 {
        commit_outbox_scope(&mut database, 7, 11, ordinal);
    }
    commit_outbox_scope(&mut database, 7, 12, 1);
    let authority = Arc::new(Mutex::new(database));
    let sink = ProbeSink {
        authority: Arc::clone(&authority),
        durable: BTreeMap::new(),
        append_order: Vec::new(),
        append_calls: 0,
        lose_first_response: false,
        retryable_failure_owner: None,
    };
    let worker = LogicalOutboxWorker::start(
        sink,
        LogicalOutboxWorkerConfig {
            publish_budget: LogicalOutboxPublishBudget::new(1, 8 * 1024 * 1024).unwrap(),
        },
    )
    .unwrap();
    let hot = LogicalOutboxOwnerScope::new(7, 11).unwrap();
    let quiet = LogicalOutboxOwnerScope::new(7, 12).unwrap();
    let relay = LogicalOutboxRelay::start_scopes(
        Arc::clone(&authority),
        worker,
        vec![hot, quiet],
        LogicalOutboxRelayConfig {
            poll_interval: Duration::from_millis(5),
            operation_timeout: Duration::from_secs(1),
        },
    )
    .unwrap();
    wait_for_acknowledgements(&relay, 5);
    assert_eq!(
        authority
            .lock()
            .unwrap()
            .logical_outbox_status(hot.tenant_id, hot.owner_user_id)
            .unwrap()
            .published_sequence,
        4
    );
    assert_eq!(
        authority
            .lock()
            .unwrap()
            .logical_outbox_status(quiet.tenant_id, quiet.owner_user_id)
            .unwrap()
            .published_sequence,
        1
    );
    let (sink, publisher, worker, metrics) = relay
        .shutdown_until(Instant::now() + Duration::from_secs(1))
        .unwrap();
    assert_eq!(&sink.append_order[..2], &[hot, quiet]);
    assert_eq!(sink.durable.len(), 5);
    assert_eq!(publisher.published_records, 5);
    assert_eq!(worker.completed_batches, 5);
    assert_eq!(metrics.acknowledged_records, 5);
}

#[test]
fn retryable_failure_for_one_owner_does_not_starve_another_owner() {
    let (mut database, _) = relay_test_authority(46);
    commit_outbox_scope(&mut database, 7, 11, 1);
    commit_outbox_scope(&mut database, 7, 12, 1);
    let authority = Arc::new(Mutex::new(database));
    let sink = ProbeSink {
        authority: Arc::clone(&authority),
        durable: BTreeMap::new(),
        append_order: Vec::new(),
        append_calls: 0,
        lose_first_response: false,
        retryable_failure_owner: Some(11),
    };
    let worker = LogicalOutboxWorker::start(
        sink,
        LogicalOutboxWorkerConfig {
            publish_budget: LogicalOutboxPublishBudget::new(1, 8 * 1024 * 1024).unwrap(),
        },
    )
    .unwrap();
    let failing = LogicalOutboxOwnerScope::new(7, 11).unwrap();
    let healthy = LogicalOutboxOwnerScope::new(7, 12).unwrap();
    let relay = LogicalOutboxRelay::start_scopes(
        Arc::clone(&authority),
        worker,
        vec![failing, healthy],
        LogicalOutboxRelayConfig {
            poll_interval: Duration::from_millis(5),
            operation_timeout: Duration::from_secs(1),
        },
    )
    .unwrap();
    wait_for_acknowledgements(&relay, 1);
    // Stop the retrying sink before the test thread inspects authority.
    // Otherwise this test's own lock can make ProbeSink falsely report
    // that relay I/O retained the mutex.
    let (sink, publisher, _, metrics) = relay
        .shutdown_until(Instant::now() + Duration::from_secs(1))
        .unwrap();
    assert_eq!(
        authority
            .lock()
            .unwrap()
            .logical_outbox_status(failing.tenant_id, failing.owner_user_id)
            .unwrap()
            .published_sequence,
        0
    );
    assert_eq!(
        authority
            .lock()
            .unwrap()
            .logical_outbox_status(healthy.tenant_id, healthy.owner_user_id)
            .unwrap()
            .published_sequence,
        1
    );
    assert_eq!(&sink.append_order[..2], &[failing, healthy]);
    assert!(publisher.failures >= 1);
    assert_eq!(metrics.retryable_failures, publisher.failures);
    assert_eq!(metrics.acknowledged_records, 1);
    assert!(!metrics.terminal);
}

#[test]
fn aggregate_owner_scopes_remain_unique_nonzero_without_a_count_quota() {
    assert!(validate_scopes(&[]).is_err());
    assert!(validate_scopes(
        &[LogicalOutboxOwnerScope {
            tenant_id: 7,
            owner_user_id: 11,
        }; 131]
    )
    .is_err());
    assert!(validate_scopes(&[
        LogicalOutboxOwnerScope::new(7, 11).unwrap(),
        LogicalOutboxOwnerScope::new(7, 11).unwrap(),
    ])
    .is_err());
    assert!(LogicalOutboxOwnerScope::new(0, 11).is_err());
    assert!(LogicalOutboxOwnerScope::new(7, 0).is_err());
    let many_scopes = (1..=131)
        .map(|owner_user_id| LogicalOutboxOwnerScope {
            tenant_id: 7,
            owner_user_id: owner_user_id as u64,
        })
        .collect::<Vec<_>>();
    validate_scopes(&many_scopes).unwrap();
}

#[test]
fn lost_sink_response_is_retried_and_acknowledged_exactly_once() {
    let (mut database, _) = relay_test_authority(42);
    commit_outbox(&mut database, 1);
    let authority = Arc::new(Mutex::new(database));
    let relay = start_relay(Arc::clone(&authority), true);
    wait_for_acknowledgements(&relay, 1);
    let (sink, publisher, _, metrics) = relay
        .shutdown_until(Instant::now() + Duration::from_secs(1))
        .unwrap();
    assert_eq!(sink.durable.len(), 1);
    assert_eq!(sink.append_calls, 2);
    assert_eq!(publisher.failures, 1);
    assert_eq!(publisher.published_records, 1);
    assert_eq!(metrics.retryable_failures, 1);
    assert_eq!(metrics.acknowledged_records, 1);
    assert!(!metrics.terminal);
}

#[test]
fn every_relay_authority_io_failure_retries_or_stops_on_restart_required_state() {
    let (baseline_authority, baseline_vfs) = simulated_authority();
    let baseline_relay = start_relay(Arc::clone(&baseline_authority), false);
    wait_for_relay_outcome(&baseline_relay);
    baseline_relay
        .shutdown_until(Instant::now() + Duration::from_secs(1))
        .unwrap();
    let operation_count = baseline_vfs.trace().unwrap().len() as u64;

    for operation_number in 1..=operation_count {
        let (authority, vfs) = simulated_authority();
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let relay = start_relay(Arc::clone(&authority), false);
        wait_for_relay_outcome(&relay);
        let metrics = relay.metrics();
        if metrics.terminal {
            assert!(authority.lock().unwrap().is_restart_required());
            assert!(relay.terminal_error().is_some());
        } else {
            assert_eq!(metrics.acknowledged_records, 1);
        }
        relay
            .shutdown_until(Instant::now() + Duration::from_secs(1))
            .unwrap();
    }
}

#[test]
fn concrete_authority_relay_and_engine_sink_reopen_at_the_same_prefix() {
    let authority_path = std::path::Path::new("/authority");
    let sink_path = std::path::Path::new("/sink");
    let (mut database, authority_vfs) = relay_test_authority(44);
    let sink_vfs = relay_test_vfs(sink_path);
    commit_outbox(&mut database, 1);
    commit_outbox(&mut database, 2);
    let authority = Arc::new(Mutex::new(database));
    let sink = EngineLogicalOutboxSink::initialize_with_vfs(
        sink_path,
        sink_vfs.clone(),
        7,
        11,
        1024 * 1024,
    )
    .unwrap();
    let worker = LogicalOutboxWorker::start(sink, LogicalOutboxWorkerConfig::default()).unwrap();
    let relay = LogicalOutboxRelay::start(
        Arc::clone(&authority),
        worker,
        7,
        11,
        LogicalOutboxRelayConfig {
            poll_interval: Duration::from_millis(5),
            operation_timeout: Duration::from_secs(1),
        },
    )
    .unwrap();
    wait_for_acknowledgements(&relay, 2);
    let (sink, _, _, metrics) = relay
        .shutdown_until(Instant::now() + Duration::from_secs(1))
        .unwrap();
    assert_eq!(sink.status().durable_sequence, 2);
    assert_eq!(metrics.acknowledged_records, 2);
    drop(sink);
    drop(authority);

    authority_vfs.crash().unwrap();
    sink_vfs.crash().unwrap();
    let mut reopened_authority =
        AuthorityDatabase::open_with_vfs(authority_path, authority_vfs).unwrap();
    reopened_authority
        .configure_logical_outbox(&[44; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    assert_eq!(
        reopened_authority
            .logical_outbox_status(7, 11)
            .unwrap()
            .published_sequence,
        2
    );
    let reopened_sink =
        EngineLogicalOutboxSink::open_with_vfs(sink_path, sink_vfs, 7, 11, 1024 * 1024).unwrap();
    assert_eq!(reopened_sink.status().durable_sequence, 2);
}

#[test]
fn relay_drains_all_scopes_beyond_former_quota_and_joins_its_workers() {
    // The drain bound specifies relay scheduling, not the host volume:
    // 131 scopes cost 262 durable syncs, seconds of fsync on some disks.
    let authority_vfs = Arc::new(DeterministicVfs::new(None));
    let sink_vfs = Arc::new(DeterministicVfs::new(None));
    let authority_path = std::path::Path::new("/authority");
    let sink_path = std::path::Path::new("/sink");
    for (vfs, path) in [(&authority_vfs, authority_path), (&sink_vfs, sink_path)] {
        vfs.create_dir(path).unwrap();
        vfs.sync_directory(std::path::Path::new("/")).unwrap();
    }
    let scopes = (1..=131)
        .map(|owner| LogicalOutboxOwnerScope::new(7, owner).unwrap())
        .collect::<Vec<_>>();
    let sink_config = MultiplexedEngineLogicalOutboxSinkConfig {
        administrative_scope: LogicalOutboxOwnerScope::new(99, 101).unwrap(),
        source_scopes: scopes.clone(),
        max_logical_bytes: 1,
    };
    let mut database =
        AuthorityDatabase::initialize_with_vfs(authority_path, authority_vfs).unwrap();
    database.configure_logical_outbox(&[47; 32], 1, 1).unwrap();
    for scope in &scopes {
        commit_outbox_scope(&mut database, scope.tenant_id, scope.owner_user_id, 1);
    }
    let authority = Arc::new(Mutex::new(database));
    let sink = MultiplexedEngineLogicalOutboxSink::initialize_with_vfs(
        sink_path,
        sink_vfs.clone(),
        sink_config.clone(),
    )
    .unwrap();
    let worker = LogicalOutboxWorker::start(sink, LogicalOutboxWorkerConfig::default()).unwrap();
    let started = Instant::now();
    let relay = LogicalOutboxRelay::start_scopes(
        Arc::clone(&authority),
        worker,
        scopes.clone(),
        LogicalOutboxRelayConfig {
            poll_interval: Duration::from_millis(5),
            operation_timeout: Duration::from_secs(5),
        },
    )
    .unwrap();
    wait_for_acknowledgements(&relay, 131);
    let (sink, _, worker_metrics, relay_metrics) = relay
        .shutdown_until(Instant::now() + Duration::from_secs(5))
        .unwrap();
    assert_eq!(sink.status().durable_records, 131);
    assert_eq!(relay_metrics.acknowledged_records, 131);
    assert_eq!(worker_metrics.resident_bytes, 0);
    for scope in scopes {
        assert_eq!(
            authority
                .lock()
                .unwrap()
                .logical_outbox_status(scope.tenant_id, scope.owner_user_id)
                .unwrap()
                .pending_bytes,
            0
        );
    }
    eprintln!(
        "relay_scope_demand scopes=131 elapsed_us={} resident_bytes=0 joined=true",
        started.elapsed().as_micros()
    );
    drop(sink);
    let reopened =
        MultiplexedEngineLogicalOutboxSink::open_with_vfs(sink_path, sink_vfs, sink_config)
            .unwrap();
    assert_eq!(reopened.status().active_owner_scopes, 131);
    assert_eq!(reopened.status().durable_records, 131);
}

#[test]
fn multiplexed_engine_sink_drains_two_authorities_and_reopens_without_scanning() {
    let sink_path = std::path::Path::new("/sink");
    let (mut database, authority_vfs) = relay_test_authority(47);
    let sink_vfs = relay_test_vfs(sink_path);
    let hot = LogicalOutboxOwnerScope::new(7, 11).unwrap();
    let quiet = LogicalOutboxOwnerScope::new(7, 12).unwrap();
    let sink_config = MultiplexedEngineLogicalOutboxSinkConfig {
        administrative_scope: LogicalOutboxOwnerScope::new(99, 101).unwrap(),
        source_scopes: vec![hot, quiet],
        max_logical_bytes: 1024 * 1024,
    };
    commit_outbox_scope(&mut database, hot.tenant_id, hot.owner_user_id, 1);
    commit_outbox_scope(&mut database, hot.tenant_id, hot.owner_user_id, 2);
    commit_outbox_scope(&mut database, quiet.tenant_id, quiet.owner_user_id, 1);
    let authority = Arc::new(Mutex::new(database));
    let sink = MultiplexedEngineLogicalOutboxSink::initialize_with_vfs(
        sink_path,
        sink_vfs.clone(),
        sink_config.clone(),
    )
    .unwrap();
    let worker = LogicalOutboxWorker::start(sink, LogicalOutboxWorkerConfig::default()).unwrap();
    let relay = LogicalOutboxRelay::start_scopes(
        Arc::clone(&authority),
        worker,
        vec![hot, quiet],
        LogicalOutboxRelayConfig {
            poll_interval: Duration::from_millis(5),
            operation_timeout: Duration::from_secs(1),
        },
    )
    .unwrap();
    wait_for_acknowledgements(&relay, 3);
    let (sink, _, worker_metrics, relay_metrics) = relay
        .shutdown_until(Instant::now() + Duration::from_secs(1))
        .unwrap();
    assert_eq!(sink.status().active_owner_scopes, 2);
    assert_eq!(sink.status().durable_records, 3);
    assert_eq!(worker_metrics.completed_batches, 2);
    assert_eq!(relay_metrics.acknowledged_records, 3);
    drop(sink);
    drop(authority);

    authority_vfs.crash().unwrap();
    sink_vfs.crash().unwrap();
    let reopened =
        MultiplexedEngineLogicalOutboxSink::open_with_vfs(sink_path, sink_vfs, sink_config)
            .unwrap();
    assert_eq!(reopened.status().active_owner_scopes, 2);
    assert_eq!(reopened.status().durable_records, 3);
}
