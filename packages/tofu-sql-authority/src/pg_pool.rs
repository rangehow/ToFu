//! Demand-created PostgreSQL connection pool with RAII [`PgLease`] drop guards.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::{PgConfig, PgConnection, PgError, TxStatus};
use crate::error::StorageError;
use crate::sync_util::{lock_unpoisoned, wait_unpoisoned};

struct PooledSlot {
    connection: PgConnection,
    created_at: Instant,
    last_used_at: Instant,
}

struct PoolState {
    idle: VecDeque<PooledSlot>,
    active: usize,
    peak: usize,
    rotations: u64,
    connections_created: u64,
    closed: bool,
}

struct PgPoolInner {
    config: PgConfig,
    idle_reuse_hint: usize,
    max_lifetime: Duration,
    idle_lifetime: Duration,
    state: Mutex<PoolState>,
    condvar: Condvar,
}

impl PgPoolInner {
    fn open_configured_connection(&self, deadline: Instant) -> Result<PgConnection, PgError> {
        let now = Instant::now();
        if now >= deadline {
            return Err(PgError::timeout("PostgreSQL connection deadline expired"));
        }
        let timeout = (deadline - now).min(self.config.connect_timeout).max(Duration::from_secs(1));
        let cfg = self.config.clone().with_connect_timeout(timeout);
        let mut conn = PgConnection::connect(&cfg)?;
        // Match adapters/postgres::_PgPool::_configure.
        conn.simple_query("SET SESSION idle_in_transaction_session_timeout = 5000")?;
        Ok(conn)
    }

    fn release_slot(&self, connection: Option<PgConnection>, created_at: Instant, broken: bool) {
        let Some(mut conn) = connection else {
            let mut state = lock_unpoisoned(&self.state);
            state.active = state.active.saturating_sub(1);
            self.condvar.notify_all();
            return;
        };
        let mut retire = broken;
        if !retire && (conn.rollback().is_err() || conn.tx_status != TxStatus::Idle) {
            retire = true;
        }

        let mut expired: Vec<PooledSlot> = Vec::new();
        let should_terminate = {
            let mut state = lock_unpoisoned(&self.state);
            if retire {
                state.rotations += 1;
            }
            if !retire && !state.closed {
                let now = Instant::now();
                state.idle.push_back(PooledSlot { connection: conn, created_at, last_used_at: now });
                // Immediately retire surplus idle connections above `idle_reuse_hint`
                // so burst concurrency never holds excess PG backends open for 60s.
                while state.idle.len() > self.idle_reuse_hint {
                    if let Some(old) = state.idle.pop_front() {
                        expired.push(old);
                        state.rotations += 1;
                    }
                }
                if expired.is_empty() {
                    state.active = state.active.saturating_sub(1);
                    self.condvar.notify_all();
                    return;
                }
                None
            } else {
                Some(conn)
            }
        };

        for mut slot in expired {
            slot.connection.terminate();
        }
        if let Some(mut conn) = should_terminate {
            conn.terminate();
        }
        let mut state = lock_unpoisoned(&self.state);
        state.active = state.active.saturating_sub(1);
        self.condvar.notify_all();
    }
}

/// RAII guard for the in-flight `active` counter while opening a connection
/// before a [`PgLease`] has been constructed.
struct AcquireActiveGuard<'a> {
    inner: &'a PgPoolInner,
    armed: bool,
}

impl<'a> AcquireActiveGuard<'a> {
    fn new(inner: &'a PgPoolInner) -> Self {
        Self { inner, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for AcquireActiveGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            let mut state = lock_unpoisoned(&self.inner.state);
            state.active = state.active.saturating_sub(1);
            self.inner.condvar.notify_all();
        }
    }
}

pub struct PgPool {
    inner: Arc<PgPoolInner>,
}

/// RAII lease to one live [`PgConnection`]. Dropping the lease unconditionally
/// rolls back or retires the connection and decrements `active`, preventing
/// `PgPool::close()` from ever deadlocking on unwind.
pub struct PgLease {
    pool: Arc<PgPoolInner>,
    connection: Option<PgConnection>,
    created_at: Instant,
    broken: bool,
    released: bool,
}

impl PgLease {
    pub fn connection_mut(&mut self) -> &mut PgConnection {
        self.connection.as_mut().expect("leased PG connection present")
    }

    pub fn mark_broken(&mut self) {
        self.broken = true;
    }
}

impl Drop for PgLease {
    fn drop(&mut self) {
        if !self.released {
            self.released = true;
            let conn = self.connection.take();
            self.pool.release_slot(conn, self.created_at, self.broken);
        }
    }
}

impl PgPool {
    pub fn new(config: PgConfig, idle_reuse_hint: usize, max_lifetime: Duration, idle_lifetime: Duration) -> Self {
        Self {
            inner: Arc::new(PgPoolInner {
                config,
                idle_reuse_hint: idle_reuse_hint.max(1),
                max_lifetime,
                idle_lifetime,
                state: Mutex::new(PoolState {
                    idle: VecDeque::new(),
                    active: 0,
                    peak: 0,
                    rotations: 0,
                    connections_created: 0,
                    closed: false,
                }),
                condvar: Condvar::new(),
            }),
        }
    }

    pub fn acquire(&self, deadline: Instant) -> Result<PgLease, StorageError> {
        let slot = {
            let mut state = lock_unpoisoned(&self.inner.state);
            if state.closed {
                return Err(StorageError::new("database_unavailable", "Storage connection is not available"));
            }
            if Instant::now() >= deadline {
                return Err(StorageError::retryable("database_timeout", "Storage connection deadline expired", 25));
            }
            let slot = state.idle.pop_back(); // LIFO reuse so cold surplus ages out.
            state.active += 1;
            if state.active > state.peak {
                state.peak = state.active;
            }
            slot
        };

        let mut active_guard = AcquireActiveGuard::new(&self.inner);
        let now = Instant::now();
        let acquired = match slot {
            None => self.inner.open_configured_connection(deadline).map(|connection| {
                let mut state = lock_unpoisoned(&self.inner.state);
                state.connections_created += 1;
                (connection, now)
            }),
            Some(mut existing) => {
                let expired = now.duration_since(existing.created_at) >= self.inner.max_lifetime
                    || now.duration_since(existing.last_used_at) >= self.inner.idle_lifetime
                    || existing.connection.tx_status != TxStatus::Idle;
                if expired {
                    existing.connection.terminate();
                    drop(existing);
                    self.inner.open_configured_connection(deadline).map(|connection| {
                        let mut state = lock_unpoisoned(&self.inner.state);
                        state.connections_created += 1;
                        state.rotations += 1;
                        (connection, now)
                    })
                } else {
                    Ok((existing.connection, existing.created_at))
                }
            }
        };

        match acquired {
            Ok((mut connection, created_at)) => {
                if Instant::now() >= deadline {
                    connection.terminate();
                    return Err(StorageError::retryable("database_timeout", "Storage connection deadline expired", 25));
                }
                active_guard.disarm();
                Ok(PgLease {
                    pool: Arc::clone(&self.inner),
                    connection: Some(connection),
                    created_at,
                    broken: false,
                    released: false,
                })
            }
            Err(err) => Err(err.to_storage_error()),
        }
    }

    pub fn release(&self, lease: PgLease) {
        drop(lease);
    }

    pub fn begin_close(&self) {
        let mut state = lock_unpoisoned(&self.inner.state);
        state.closed = true;
        self.inner.condvar.notify_all();
    }

    pub fn close(&self) {
        self.begin_close();
        let idle = {
            let mut state = lock_unpoisoned(&self.inner.state);
            while state.active > 0 {
                state = wait_unpoisoned(&self.inner.condvar, state);
            }
            std::mem::take(&mut state.idle)
        };
        for mut slot in idle {
            slot.connection.terminate();
        }
    }

    pub fn metrics(&self) -> Value {
        let state = lock_unpoisoned(&self.inner.state);
        let idle = state.idle.len();
        json!({
            "pool_available": idle,
            "pool_size": idle + state.active,
            "pool_min": 0,
            "pool_max": 0,
            "idle_reuse_hint": self.inner.idle_reuse_hint,
            "requests_waiting": 0,
            "connections_num": state.connections_created,
            "active_leases": state.active,
            "peak_leases": state.peak,
            "rotations": state.rotations,
        })
    }
}
