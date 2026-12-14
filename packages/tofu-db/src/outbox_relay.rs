//! Automatic bounded delivery from explicit authority owner scopes to a durable sink.
//!
//! The relay holds the authority mutex only while fetching a bounded pending
//! page or committing one ordered acknowledgement. Sink I/O always happens on
//! the isolated outbox worker with no authority borrow. Polling is bounded and
//! can also be explicitly notified after a foreground commit.

use std::collections::BTreeSet;
use std::io;
use std::panic::{self, AssertUnwindSafe};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::authority::AuthorityDatabase;
pub use crate::outbox_publisher::LogicalOutboxOwnerScope;
use crate::outbox_publisher::{LogicalOutboxPublisherMetrics, LogicalOutboxSink};
use crate::outbox_worker::{LogicalOutboxWorker, LogicalOutboxWorkerMetrics};

pub const MIN_OUTBOX_RELAY_POLL_INTERVAL: Duration = Duration::from_millis(5);
pub const MAX_OUTBOX_RELAY_POLL_INTERVAL: Duration = Duration::from_secs(1);
pub const MIN_OUTBOX_RELAY_OPERATION_TIMEOUT: Duration = Duration::from_millis(10);
pub const MAX_OUTBOX_RELAY_OPERATION_TIMEOUT: Duration = Duration::from_secs(60);
const DROP_DRAIN_WAIT: Duration = Duration::from_millis(100);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LogicalOutboxRelayConfig {
    pub poll_interval: Duration,
    pub operation_timeout: Duration,
}

impl Default for LogicalOutboxRelayConfig {
    fn default() -> Self {
        Self {
            poll_interval: Duration::from_millis(250),
            operation_timeout: Duration::from_secs(5),
        }
    }
}

impl LogicalOutboxRelayConfig {
    fn validate(self) -> io::Result<Self> {
        if !(MIN_OUTBOX_RELAY_POLL_INTERVAL..=MAX_OUTBOX_RELAY_POLL_INTERVAL)
            .contains(&self.poll_interval)
        {
            return Err(invalid_input(
                "logical outbox relay poll interval is outside 5 ms to 1 s",
            ));
        }
        if !(MIN_OUTBOX_RELAY_OPERATION_TIMEOUT..=MAX_OUTBOX_RELAY_OPERATION_TIMEOUT)
            .contains(&self.operation_timeout)
        {
            return Err(invalid_input(
                "logical outbox relay operation timeout is outside 10 ms to 60 s",
            ));
        }
        Ok(self)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct LogicalOutboxRelayMetrics {
    pub polls: u64,
    pub empty_polls: u64,
    pub published_batches: u64,
    pub published_records: u64,
    pub acknowledged_records: u64,
    pub retryable_failures: u64,
    pub deadline_expirations: u64,
    pub terminal: bool,
}

#[derive(Clone, Debug)]
struct ErrorSnapshot {
    kind: io::ErrorKind,
    message: String,
}

impl ErrorSnapshot {
    fn capture(error: &io::Error) -> Self {
        Self {
            kind: error.kind(),
            message: error.to_string(),
        }
    }

    fn into_error(self) -> io::Error {
        io::Error::new(self.kind, self.message)
    }
}

struct RelayState {
    stopping: bool,
    metrics: LogicalOutboxRelayMetrics,
    terminal_error: Option<ErrorSnapshot>,
}

struct Shared {
    state: Mutex<RelayState>,
    wake: Condvar,
}

pub struct LogicalOutboxRelay<S: LogicalOutboxSink + 'static> {
    shared: Arc<Shared>,
    worker: Option<Arc<LogicalOutboxWorker<S>>>,
    relay: Option<JoinHandle<()>>,
    finished: Option<mpsc::Receiver<()>>,
}

fn invalid_input(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn validate_scopes(scopes: &[LogicalOutboxOwnerScope]) -> io::Result<()> {
    if scopes.is_empty() {
        return Err(invalid_input(
            "logical outbox relay requires at least one explicit owner scope",
        ));
    }
    let mut unique_scopes = BTreeSet::new();
    for scope in scopes {
        LogicalOutboxOwnerScope::new(scope.tenant_id, scope.owner_user_id)?;
        if !unique_scopes.insert(*scope) {
            return Err(invalid_input(
                "logical outbox relay owner scopes must be unique",
            ));
        }
    }
    Ok(())
}

fn state(shared: &Shared) -> MutexGuard<'_, RelayState> {
    shared
        .state
        .lock()
        .unwrap_or_else(|error| error.into_inner())
}

fn should_stop(shared: &Shared) -> bool {
    state(shared).stopping
}

fn terminal_kind(kind: io::ErrorKind) -> bool {
    matches!(
        kind,
        io::ErrorKind::InvalidData
            | io::ErrorKind::InvalidInput
            | io::ErrorKind::PermissionDenied
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::NotFound
    )
}

fn record_failure(shared: &Shared, error: &io::Error, authority_restart_required: bool) -> bool {
    let mut guard = state(shared);
    if error.kind() == io::ErrorKind::TimedOut {
        guard.metrics.deadline_expirations = guard.metrics.deadline_expirations.saturating_add(1);
    }
    if authority_restart_required || terminal_kind(error.kind()) {
        guard.stopping = true;
        guard.metrics.terminal = true;
        guard.terminal_error = Some(ErrorSnapshot::capture(error));
        true
    } else {
        guard.metrics.retryable_failures = guard.metrics.retryable_failures.saturating_add(1);
        false
    }
}

fn close_after_panic(shared: &Shared) {
    let mut guard = state(shared);
    guard.stopping = true;
    guard.metrics.terminal = true;
    guard.terminal_error = Some(ErrorSnapshot {
        kind: io::ErrorKind::Other,
        message: "logical outbox relay panicked".to_owned(),
    });
    drop(guard);
    shared.wake.notify_all();
}

fn wait_for_work(shared: &Shared, interval: Duration) {
    let guard = state(shared);
    if !guard.stopping {
        drop(
            shared
                .wake
                .wait_timeout(guard, interval)
                .unwrap_or_else(|error| error.into_inner()),
        );
    }
}

fn run_relay<S: LogicalOutboxSink + 'static>(
    authority: &Arc<Mutex<AuthorityDatabase>>,
    worker: &Arc<LogicalOutboxWorker<S>>,
    shared: &Shared,
    scopes: &[LogicalOutboxOwnerScope],
    config: LogicalOutboxRelayConfig,
) {
    let budget = worker.publish_budget();
    let mut scope_index = 0_usize;
    let mut consecutive_empty_scopes = 0_usize;
    while !should_stop(shared) {
        let scope = scopes[scope_index];
        {
            let mut guard = state(shared);
            guard.metrics.polls = guard.metrics.polls.saturating_add(1);
        }
        let pending = match authority.lock() {
            Ok(database) => database.logical_outbox_pending_bounded(
                scope.tenant_id,
                scope.owner_user_id,
                budget.max_records,
                budget.max_bytes,
            ),
            Err(_) => Err(io::Error::other(
                "logical outbox authority lock is poisoned",
            )),
        };
        let pending = match pending {
            Ok(pending) => pending,
            Err(error) => {
                let restart_required = authority
                    .lock()
                    .map(|database| database.is_restart_required())
                    .unwrap_or(true);
                if record_failure(shared, &error, restart_required) {
                    break;
                }
                wait_for_work(shared, config.poll_interval);
                scope_index = (scope_index + 1) % scopes.len();
                consecutive_empty_scopes = 0;
                continue;
            }
        };
        if pending.is_empty() {
            let mut guard = state(shared);
            guard.metrics.empty_polls = guard.metrics.empty_polls.saturating_add(1);
            drop(guard);
            scope_index = (scope_index + 1) % scopes.len();
            consecutive_empty_scopes += 1;
            if consecutive_empty_scopes == scopes.len() {
                wait_for_work(shared, config.poll_interval);
                consecutive_empty_scopes = 0;
            }
            continue;
        }
        consecutive_empty_scopes = 0;

        let deadline = Instant::now() + config.operation_timeout;
        let result = match worker.submit(pending, deadline) {
            Ok(result) => result,
            Err(error) => {
                let worker_terminal = worker
                    .metrics()
                    .map(|metrics| metrics.terminal)
                    .unwrap_or(true);
                if record_failure(shared, &error, worker_terminal) {
                    break;
                }
                wait_for_work(shared, config.poll_interval);
                scope_index = (scope_index + 1) % scopes.len();
                consecutive_empty_scopes = 0;
                continue;
            }
        };
        {
            let mut guard = state(shared);
            guard.metrics.published_batches = guard.metrics.published_batches.saturating_add(1);
            guard.metrics.published_records = guard
                .metrics
                .published_records
                .saturating_add(result.receipts.len() as u64);
        }

        let mut retry = false;
        for receipt in result.receipts {
            if should_stop(shared) {
                return;
            }
            if Instant::now() >= deadline {
                record_failure(
                    shared,
                    &io::Error::new(
                        io::ErrorKind::TimedOut,
                        "logical outbox relay ACK deadline expired",
                    ),
                    false,
                );
                retry = true;
                break;
            }
            let acknowledgement = match authority.lock() {
                Ok(mut database) => database.logical_outbox_acknowledge(
                    receipt.tenant_id,
                    receipt.owner_user_id,
                    receipt.sequence,
                    receipt.event_id,
                ),
                Err(_) => Err(io::Error::other(
                    "logical outbox authority lock is poisoned",
                )),
            };
            if let Err(error) = acknowledgement {
                let restart_required = authority
                    .lock()
                    .map(|database| database.is_restart_required())
                    .unwrap_or(true);
                if record_failure(shared, &error, restart_required) {
                    return;
                }
                retry = true;
                break;
            }
            let mut guard = state(shared);
            guard.metrics.acknowledged_records =
                guard.metrics.acknowledged_records.saturating_add(1);
        }
        if retry {
            wait_for_work(shared, config.poll_interval);
        }
        scope_index = (scope_index + 1) % scopes.len();
    }
}

impl<S: LogicalOutboxSink + 'static> LogicalOutboxRelay<S> {
    pub fn start(
        authority: Arc<Mutex<AuthorityDatabase>>,
        worker: LogicalOutboxWorker<S>,
        tenant_id: u64,
        owner_user_id: u64,
        config: LogicalOutboxRelayConfig,
    ) -> io::Result<Self> {
        Self::start_scopes(
            authority,
            worker,
            vec![LogicalOutboxOwnerScope::new(tenant_id, owner_user_id)?],
            config,
        )
    }

    pub fn start_scopes(
        authority: Arc<Mutex<AuthorityDatabase>>,
        worker: LogicalOutboxWorker<S>,
        scopes: Vec<LogicalOutboxOwnerScope>,
        config: LogicalOutboxRelayConfig,
    ) -> io::Result<Self> {
        let config = config.validate()?;
        validate_scopes(&scopes)?;
        let shared = Arc::new(Shared {
            state: Mutex::new(RelayState {
                stopping: false,
                metrics: LogicalOutboxRelayMetrics::default(),
                terminal_error: None,
            }),
            wake: Condvar::new(),
        });
        let worker = Arc::new(worker);
        let relay_authority = Arc::clone(&authority);
        let relay_worker = Arc::clone(&worker);
        let relay_shared = Arc::clone(&shared);
        let (finished_sender, finished_receiver) = mpsc::sync_channel(1);
        let relay = thread::Builder::new()
            .name("tofu-db-outbox-relay".to_owned())
            .spawn(move || {
                let outcome = panic::catch_unwind(AssertUnwindSafe(|| {
                    run_relay(
                        &relay_authority,
                        &relay_worker,
                        relay_shared.as_ref(),
                        &scopes,
                        config,
                    );
                }));
                if outcome.is_err() {
                    close_after_panic(relay_shared.as_ref());
                }
                let _ = finished_sender.send(());
            })?;
        Ok(Self {
            shared,
            worker: Some(worker),
            relay: Some(relay),
            finished: Some(finished_receiver),
        })
    }

    pub fn notify_new_work(&self) {
        self.shared.wake.notify_one();
    }

    pub fn metrics(&self) -> LogicalOutboxRelayMetrics {
        state(self.shared.as_ref()).metrics
    }

    pub fn terminal_error(&self) -> Option<io::Error> {
        state(self.shared.as_ref())
            .terminal_error
            .clone()
            .map(ErrorSnapshot::into_error)
    }

    fn stop(&self) {
        state(self.shared.as_ref()).stopping = true;
        self.shared.wake.notify_all();
    }

    pub fn shutdown_until(
        mut self,
        deadline: Instant,
    ) -> io::Result<(
        S,
        LogicalOutboxPublisherMetrics,
        LogicalOutboxWorkerMetrics,
        LogicalOutboxRelayMetrics,
    )> {
        self.stop();
        let finished = self
            .finished
            .take()
            .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "outbox relay is stopped"))?;
        if matches!(
            finished.recv_timeout(deadline.saturating_duration_since(Instant::now())),
            Err(mpsc::RecvTimeoutError::Timeout)
        ) {
            self.relay.take();
            self.worker.take();
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "logical outbox relay shutdown deadline expired",
            ));
        }
        self.relay
            .take()
            .expect("relay handle exists while receiver exists")
            .join()
            .map_err(|_| io::Error::other("logical outbox relay join failed"))?;
        let worker = Arc::try_unwrap(
            self.worker
                .take()
                .expect("relay owns its outbox worker until shutdown"),
        )
        .map_err(|_| io::Error::other("logical outbox worker is still referenced"))?;
        let relay_metrics = self.metrics();
        let (sink, publisher_metrics, worker_metrics) = worker.shutdown_until(deadline)?;
        Ok((sink, publisher_metrics, worker_metrics, relay_metrics))
    }
}

impl<S: LogicalOutboxSink + 'static> Drop for LogicalOutboxRelay<S> {
    fn drop(&mut self) {
        self.stop();
        if let (Some(finished), Some(relay)) = (self.finished.take(), self.relay.take()) {
            if finished.recv_timeout(DROP_DRAIN_WAIT).is_ok() {
                let _ = relay.join();
            }
        }
    }
}

#[cfg(test)]
#[path = "outbox_relay_tests.rs"]
mod tests;
