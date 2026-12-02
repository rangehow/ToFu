//! Automatic background maintenance daemon for `tofu-engine`.
//!
//! ## Responsibility
//! Bounds uncheckpointed WAL growth and keeps cold-open latency sub-millisecond
//! by automatically running `pack_segments()` / `checkpoint()` → `collect_garbage()`
//! on a dedicated `Condvar`-driven background thread whenever active WAL bytes
//! reach the structural recovery bound [`WAL_ROTATION_BYTES`] (`16 MiB`).
//!
//! ## Invariants
//! - **Zero busy polling**: the worker sleeps indefinitely on a `parking_lot::Condvar`
//!   until signaled by a commit burst or explicit shutdown.
//! - **Zero thread leaks & clean lock ordering**: [`MaintenanceWorker::drop`]
//!   atomically signals shutdown, wakes the `Condvar`, and joins the thread
//!   BEFORE [`crate::TofuEngine`] releases its exclusive store `LOCK` file.
//! - **Zero arbitrary tuning env vars or hardware caps**: [`WAL_ROTATION_BYTES`]
//!   is a fixed structural recovery bound, and activation is explicit via
//!   [`crate::EngineConfig::auto_maintenance`].
//! - **Deterministic opt-in**: disabled by default in [`crate::EngineConfig::default`]
//!   so `DeterministicVfs` tests and DST seeds remain 100% deterministic.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use parking_lot::{Condvar, Mutex};
use serde::{Deserialize, Serialize};

/// Structural uncheckpointed WAL size threshold (`16 MiB`) that triggers
/// automatic background checkpointing, segment packing, and garbage collection.
pub const WAL_ROTATION_BYTES: u64 = 16 * 1024 * 1024;

/// Telemetry counters exposed by [`crate::TofuEngine::maintenance_stats`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct MaintenanceStats {
    /// Total automatic WAL checkpoints / rotations completed by the background worker.
    pub auto_checkpoints: u64,
    /// Total automatic `.pseg` segment pack operations completed.
    pub auto_packs: u64,
    /// Total automatic mark-and-sweep GC cycles completed.
    pub auto_gcs: u64,
    /// Active WAL bytes reclaimed during the most recent automatic checkpoint.
    pub last_wal_bytes_reclaimed: u64,
}

/// Shared wakeup, shutdown, and stats state between [`crate::TofuEngine`] and
/// [`MaintenanceWorker`].
pub(crate) struct MaintenanceSignal {
    pending: Mutex<bool>,
    condvar: Condvar,
    shutdown: AtomicBool,
    stats: Mutex<MaintenanceStats>,
}

impl MaintenanceSignal {
    pub(crate) fn new() -> Self {
        Self {
            pending: Mutex::new(false),
            condvar: Condvar::new(),
            shutdown: AtomicBool::new(false),
            stats: Mutex::new(MaintenanceStats::default()),
        }
    }

    /// Signals the background maintenance worker that work may be needed.
    pub(crate) fn notify(&self) {
        let mut pending = self.pending.lock();
        if !*pending {
            *pending = true;
            self.condvar.notify_one();
        }
    }

    /// Requests clean termination and wakes the worker immediately.
    pub(crate) fn request_shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
        let _guard = self.pending.lock();
        self.condvar.notify_all();
    }

    /// Returns `true` once shutdown has been requested.
    pub(crate) fn is_shutdown(&self) -> bool {
        self.shutdown.load(Ordering::Acquire)
    }

    /// Blocks on the `Condvar` until either work is signaled (`true`) or
    /// shutdown is requested (`false`).
    pub(crate) fn wait_for_work(&self) -> bool {
        let mut pending = self.pending.lock();
        loop {
            if self.shutdown.load(Ordering::Acquire) {
                return false;
            }
            if *pending {
                *pending = false;
                return true;
            }
            self.condvar.wait(&mut pending);
        }
    }

    pub(crate) fn record_checkpoint(&self, wal_bytes_reclaimed: u64) {
        let mut st = self.stats.lock();
        st.auto_checkpoints += 1;
        st.last_wal_bytes_reclaimed = wal_bytes_reclaimed;
    }

    pub(crate) fn record_pack(&self) {
        self.stats.lock().auto_packs += 1;
    }

    pub(crate) fn record_gc(&self) {
        self.stats.lock().auto_gcs += 1;
    }

    pub(crate) fn stats(&self) -> MaintenanceStats {
        *self.stats.lock()
    }
}

/// Owned background maintenance thread handle with deterministic `Drop` join.
pub(crate) struct MaintenanceWorker {
    signal: Arc<MaintenanceSignal>,
    handle: Option<JoinHandle<()>>,
}

impl MaintenanceWorker {
    pub(crate) fn spawn<F>(signal: Arc<MaintenanceSignal>, cycle_fn: F) -> io::Result<Self>
    where
        F: Fn(&MaintenanceSignal) + Send + 'static,
    {
        let worker_signal = Arc::clone(&signal);
        let handle = thread::Builder::new()
            .name("tofu-engine-maint".to_string())
            .spawn(move || {
                while worker_signal.wait_for_work() {
                    cycle_fn(&worker_signal);
                }
            })?;
        Ok(Self {
            signal,
            handle: Some(handle),
        })
    }
}

impl Drop for MaintenanceWorker {
    fn drop(&mut self) {
        self.signal.request_shutdown();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}
