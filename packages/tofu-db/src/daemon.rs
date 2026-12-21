//! Supervised pre-authority process boundary for the storage.v2 server.
//!
//! This module opens an explicitly initialized authority, publishes one
//! credential-free readiness envelope, and ties listener lifetime to EOF on
//! the inherited empty stdin pipe. It does not authorize application cutover.

use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use zeroize::Zeroize;

use crate::authority::AuthorityDatabase;

use crate::authority_gc::{
    AuthorityGarbageCollectionBudget, MAX_AUTHORITY_GC_ORPHAN_PAYLOAD_SEGMENT_FILES_REMOVED,
    MAX_AUTHORITY_GC_PAYLOAD_SEGMENTS_SCANNED, MAX_AUTHORITY_GC_PAYLOAD_SEGMENT_FILES_SCANNED,
    MAX_AUTHORITY_GC_TEMPORARY_BLOCK_FILES_REMOVED, MIN_AUTHORITY_GC_PAYLOAD_COMPACTION_BLOCKS,
};
use crate::background_pack::BackgroundPacker;
use crate::generated_storage_operations::STORAGE_SCHEMA_VERSION;
use crate::generated_storage_v2::PROTOCOL_VERSION;
use crate::listener::{LoopbackListenerConfig, LoopbackListenerMetrics, LoopbackServer};
use crate::maintenance::{MaintenanceScheduler, MaintenanceSchedulerConfig, MaintenanceScope};
use crate::resource_probe::{
    probe_launch_resources, DaemonResourceBudget, CONNECTION_STACK_BYTES,
    MIN_WRITABLE_VOLUME_FREE_BYTES,
};
use crate::semantic::AuthenticatedScope;
use crate::server::{FrameAdmissionBudget, StorageV2Authenticator};
use crate::turn_search_projection::TurnSearchProjection;

const MAX_READINESS_BYTES: usize = 4_096;

pub struct DaemonConfig {
    pub(crate) data_dir: PathBuf,
    pub(crate) scope: AuthenticatedScope,
    pub(crate) auth_token: [u8; 32],
    pub(crate) listener: LoopbackListenerConfig,
    pub(crate) resource_budget: DaemonResourceBudget,
    pub(crate) maintenance: MaintenanceSchedulerConfig,
    pub(crate) search_projection_dir: Option<PathBuf>,
    pub(crate) at_rest_key: Option<crate::at_rest::AtRestKey>,
    pub(crate) backup_dir: Option<std::path::PathBuf>,
    pub(crate) fastpath: Option<crate::fastpath::FastpathConfig>,
    pub(crate) fastpath_admission: crate::fastpath::FastpathAdmission,
    pub(crate) wal_durability: crate::wal::WalDurability,
    pub(crate) wal_flush_interval: std::time::Duration,
    /// An explicit `--durability` survives an automatic fastpath decline; an
    /// implied one re-derives the source volume's automatic tier.
    pub(crate) wal_durability_explicit: bool,
    /// The typed refusal an `Auto` admission declined, for readiness.
    pub(crate) fastpath_declined: Option<serde_json::Value>,
}

impl std::fmt::Debug for DaemonConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DaemonConfig")
            .field("data_dir", &self.data_dir)
            .field("scope", &self.scope)
            .field("auth_token", &"<redacted>")
            .field("listener", &self.listener)
            .field("resource_budget", &self.resource_budget)
            .field("maintenance", &self.maintenance)
            .field("search_projection_dir", &self.search_projection_dir)
            .finish()
    }
}

impl DaemonConfig {
    pub fn new(
        data_dir: &Path,
        owner_id: u64,
        tenant_id: Option<u64>,
        auth_secret: &mut [u8],
    ) -> io::Result<Self> {
        if !data_dir.is_absolute() {
            auth_secret.zeroize();
            return Err(invalid_input("tofu-db authority path must be absolute"));
        }
        if owner_id == 0 || tenant_id == Some(0) {
            auth_secret.zeroize();
            return Err(invalid_input("tofu-db daemon scope IDs must be positive"));
        }
        let auth_token_result = derive_auth_token(auth_secret);
        auth_secret.zeroize();
        let auth_token = auth_token_result?;
        let resource_budget = DaemonResourceBudget::from_snapshot_with_volume_class(
            probe_launch_resources(data_dir),
            Some(crate::resource_probe::volume_class(data_dir)),
        );
        enforce_writable_volume(resource_budget)?;
        let maintenance = MaintenanceSchedulerConfig::from_resource_budget(resource_budget);
        Ok(Self {
            data_dir: data_dir.to_path_buf(),
            scope: AuthenticatedScope {
                owner_id,
                tenant_id,
            },
            auth_token,
            listener: LoopbackListenerConfig {
                initial_connection_reservations: resource_budget.maximum_connections,
                connection_stack_bytes: resource_budget.connection_stack_bytes,
                ..LoopbackListenerConfig::default()
            },
            resource_budget,
            maintenance,
            search_projection_dir: None,
            at_rest_key: None,
            backup_dir: None,
            fastpath: None,
            fastpath_admission: crate::fastpath::FastpathAdmission::Required,
            wal_durability: crate::wal::WalDurability::default(),
            wal_flush_interval: DEFAULT_WAL_FLUSH_INTERVAL,
            wal_durability_explicit: false,
            fastpath_declined: None,
        })
    }

    /// Records whether the operator chose the durability tier explicitly.
    pub fn with_explicit_wal_durability(mut self, explicit: bool) -> Self {
        self.wal_durability_explicit = explicit;
        self
    }

    /// `Auto` serves the classic authority when first activation is refused
    /// before any relocation state exists (see `fastpath::AdmissionRefusal`).
    pub fn with_fastpath_admission(
        mut self,
        admission: crate::fastpath::FastpathAdmission,
    ) -> Self {
        self.fastpath_admission = admission;
        self
    }

    /// Selects the active-log durability policy. `strict` (the default) keeps
    /// the per-commit barrier. `normal` acknowledges after the WAL write and
    /// lets a bounded background flusher plus every publication point perform
    /// barriers, capping the acknowledged-loss window at `interval` — an
    /// explicit bounded-RPO consent, never a silent default.
    pub fn with_wal_durability(
        mut self,
        durability: crate::wal::WalDurability,
        interval: std::time::Duration,
    ) -> io::Result<Self> {
        if durability == crate::wal::WalDurability::Normal
            && interval > crate::wal::MAX_WAL_FLUSH_INTERVAL
        {
            return Err(invalid_input(
                "WAL flush interval must not exceed 1000 ms in Normal durability",
            ));
        }
        self.wal_durability = durability;
        self.wal_flush_interval = interval;
        Ok(self)
    }

    /// Supplies the opt-in block-at-rest encryption key for the authority
    /// open path. `None` keeps the plaintext real VFS.
    pub fn with_fastpath(mut self, base: &Path, interval_ms: Option<u64>) -> io::Result<Self> {
        if self.backup_dir.is_some() {
            return Err(invalid_input(
                "native fastpath owns its recovery shadow; --backup-dir must be omitted",
            ));
        }
        self.fastpath = Some(crate::fastpath::FastpathConfig::new(
            &self.data_dir,
            base,
            interval_ms,
        )?);
        Ok(self)
    }

    pub fn with_backup_dir(mut self, backup_dir: Option<std::path::PathBuf>) -> Self {
        self.backup_dir = backup_dir;
        self
    }

    pub fn with_at_rest_key(mut self, key: Option<crate::at_rest::AtRestKey>) -> Self {
        self.at_rest_key = key;
        self
    }

    pub fn with_search_projection_dir(mut self, projection_dir: &Path) -> io::Result<Self> {
        if self.scope.tenant_id.is_none() {
            return Err(invalid_input(
                "turn-search projection requires an explicit tenant ID",
            ));
        }
        validate_projection_path(&self.data_dir, projection_dir)?;
        self.search_projection_dir = Some(projection_dir.to_path_buf());
        Ok(self)
    }
}

impl Drop for DaemonConfig {
    fn drop(&mut self) {
        self.auth_token.zeroize();
    }
}

pub const DEFAULT_WAL_FLUSH_INTERVAL: std::time::Duration = std::time::Duration::from_millis(10);

/// Dedicated pack-adoption driver. Under multi-writer pressure the
/// maintenance scheduler defers its rounds almost every tick (35/37
/// deferrals measured at 8 writers), so adoption through
/// `publish_completed_pack_if_capacity` starves: the completed-pack slot
/// stays occupied, the background packer idles, staged payloads accumulate
/// into a ~59 MiB tail, and the next WAL rotation drains it synchronously
/// for ~750 ms inside the authority mutex (the medium-FUSE swarm p99).
/// This worker drives the three-phase adoption end to end — cheap
/// prepare/finish under the mutex, the whole fsync chain outside it — so
/// the packer never blocks on adoption and rotation-time backlog stays
/// near zero. The engine's three-phase lane semantics are pinned by
/// `engine::tests::prepared_adoption_*`; this loop is plumbing only.
#[cfg(test)]
pub(crate) fn run_pack_adoption_driver(
    database: Arc<Mutex<AuthorityDatabase>>,
    stopping: Arc<std::sync::atomic::AtomicBool>,
) {
    let blocks = match crate::authority_admission::lock_authority_notifying(&database) {
        Ok(guard) => guard.block_store_shared(),
        Err(_) => return,
    };
    run_pack_adoption_driver_with_blocks(database, blocks, stopping);
}

fn run_pack_adoption_driver_with_blocks(
    database: Arc<Mutex<AuthorityDatabase>>,
    blocks: Arc<crate::block::BlockStore>,
    stopping: Arc<std::sync::atomic::AtomicBool>,
) {
    use std::sync::atomic::Ordering;
    crate::fsync_stats::set_current_component(crate::fsync_stats::COMPONENT_PACK_ADOPTION_DRIVER);
    let mut hot_sample = crate::fsync_stats::foreground_hotness_sampler();
    while !stopping.load(Ordering::Acquire) {
        if crate::fsync_stats::defer_background_work(&mut hot_sample) {
            let backlog = blocks
                .unpublished_background_segment_ids()
                .map_or(0, |ids| ids.len());
            if backlog < 2 {
                if !stopping.load(Ordering::Acquire) {
                    std::thread::park_timeout(std::time::Duration::from_millis(100));
                }
                continue;
            }
        }
        // Capture the pack revision BEFORE probing under the authority lock so
        // any completion or publication-lane release occurring after the probe
        // advances the revision and prevents a lost wakeup.
        let observed = blocks.background_pack_revision();
        let mut prepared = {
            let mut guard = match crate::authority_admission::lock_authority_notifying(&database) {
                Ok(guard) => guard,
                Err(_) => return,
            };
            let _hold = crate::authority_watch::AuthorityHoldTimer::probe("pack.prepare");
            match guard.try_prepare_pack_adoption() {
                Ok(crate::engine::PackAdoptionPreparation::Ready(prepared)) => prepared,
                Ok(crate::engine::PackAdoptionPreparation::Empty)
                | Ok(crate::engine::PackAdoptionPreparation::Busy) => {
                    drop(_hold);
                    drop(guard);
                    if !stopping.load(Ordering::Acquire) {
                        let _ =
                            blocks.wait_for_background_pack_change_until_stop(observed, &stopping);
                    }
                    continue;
                }
                Err(_) => {
                    drop(_hold);
                    drop(guard);
                    if !stopping.load(Ordering::Acquire) {
                        std::thread::park_timeout(std::time::Duration::from_millis(250));
                    }
                    continue;
                }
            }
        };
        // A stop abandons a full-catalog merge or spill before CONTROL instead
        // of waiting for it; the stop's WAL retirement keeps those payloads.
        prepared.cancel_on(Arc::clone(&stopping));
        let outcome = crate::engine::publish_prepared_pack_adoption(&mut prepared);
        let mut guard = match crate::authority_admission::lock_authority_notifying(&database) {
            Ok(guard) => guard,
            Err(_) => return,
        };
        let result = {
            let _hold = crate::authority_watch::AuthorityHoldTimer::start("pack.install");
            guard.finish_pack_adoption(prepared, outcome)
        };
        match result {
            Err(error)
                if error.kind() == io::ErrorKind::WouldBlock
                    && stopping.load(Ordering::Acquire) => {}
            Err(error) => {
                crate::engine_log::error(
                    "pack_adoption",
                    &format!("pack adoption failed: {error}"),
                );
                drop(guard);
                if !stopping.load(Ordering::Acquire) {
                    std::thread::park_timeout(std::time::Duration::from_millis(250));
                }
            }
            Ok(_) => {}
        }
    }
}

/// Parks on the active WAL barrier off the authority mutex until the WAL is
/// covered while authority is held, so the `rotation.prepare` hold never waits
/// on an fsync. Bytes appended while reacquiring the authority lock restart
/// the off-lock wait; a barrier failure returns the guard so the preparation
/// observes and handles the latch itself.
fn await_rotation_handover_wal_covered<'a>(
    database: &'a Mutex<AuthorityDatabase>,
    mut guard: crate::authority_admission::NotifyingAuthorityGuard<'a>,
) -> Option<crate::authority_admission::NotifyingAuthorityGuard<'a>> {
    loop {
        let Some((barrier, target_len)) = guard.rotation_handover_unsynced_wal() else {
            return Some(guard);
        };
        drop(guard);
        let waited = barrier.wait_synced(
            target_len,
            std::time::Instant::now() + crate::wal::MAX_BARRIER_WAIT,
        );
        guard = crate::authority_admission::lock_authority_notifying(database).ok()?;
        if waited.is_err() {
            return Some(guard);
        }
    }
}

/// Dedicated rotation-checkpoint driver. At multi-writer rates the WAL
/// rotation threshold is reached every few seconds, and the synchronous
/// checkpoint writes the unprepared history tail (~58 MiB) inside the
/// authority mutex (~443 ms `ck_segments` on FUSE — the medium-swarm p99).
/// This worker runs the bulk segment encoding of each prepared rotation
/// outside the mutex (phase 2) and installs the small checkpoint tail
/// under it (phase 3). The engine's snapshot/lane semantics are pinned by
/// `engine::tests::*rotation*`; this loop is plumbing only.
pub(crate) fn run_rotation_driver(
    database: Arc<Mutex<AuthorityDatabase>>,
    stopping: Arc<std::sync::atomic::AtomicBool>,
    rotation_barrier: std::sync::Arc<crate::rotation_barrier::RotationBarrier>,
) {
    use std::sync::atomic::Ordering;
    crate::fsync_stats::set_current_component(crate::fsync_stats::COMPONENT_ROTATION_DRIVER);
    while !stopping.load(Ordering::Acquire) {
        // Capture generation BEFORE acquiring the authority lock so any signal
        // emitted during or after `take_prepared_rotation()` cannot be missed
        // before parking.
        let since = rotation_barrier.generation();
        let (prepared, pending_busy) = {
            // Blocking acquisition: a try_lock poll starves under writer
            // convoys (freshly arriving writers always beat the sleeping
            // driver), allowing the durable backlog to grow without catchup.
            // The driver owns generation preparation as well as encoding;
            // no foreground append waits for its maintenance completion.
            let waiting = crate::fsync_stats::StageTimer::diagnostic(
                crate::fsync_stats::STAGE_ROTATION_PREPARE_WAIT,
            );
            let mut guard = match crate::authority_admission::lock_authority_notifying(&database) {
                Ok(guard) => guard,
                Err(_) => return,
            };
            drop(waiting);
            if let Some(plan) = guard.rotation_handover_prestage_plan() {
                // Pre-stage the successor WAL file and pre-wait on the WAL sync
                // barrier outside the authority mutex so `rotation.prepare`
                // skips file creation, dir fsync, and bulk WAL waiting while
                // holding the global writer lock.
                drop(guard);
                let prestaged = crate::engine::prestage_rotation_handover(&plan)
                    .map_err(|error| {
                        crate::engine_log::warn(
                            "rotation_checkpoint",
                            &format!(
                                "handover WAL pre-stage failed (prepare falls back to in-hold create): {error}"
                            ),
                        );
                        error
                    })
                    .ok();
                let waiting_after_prestage = crate::fsync_stats::StageTimer::diagnostic(
                    crate::fsync_stats::STAGE_ROTATION_PREPARE_WAIT,
                );
                let guard = match crate::authority_admission::lock_authority_notifying(&database) {
                    Ok(guard) => guard,
                    Err(_) => return,
                };
                drop(waiting_after_prestage);
                // Foreground writers can append new WAL bytes while this
                // driver waits to reacquire the authority lock, so the
                // off-lock wait repeats until the WAL is covered at the
                // moment authority is held: `rotation.prepare` never blocks
                // on an fsync while holding the global writer lock.
                let Some(mut guard) = await_rotation_handover_wal_covered(&database, guard) else {
                    return;
                };
                let _hold = crate::authority_watch::AuthorityHoldTimer::start("rotation.prepare");
                let taken = guard.take_prepared_rotation_with_prestaged(prestaged);
                let busy = guard.rotation_work_pending();
                (taken, busy)
            } else {
                let _hold = crate::authority_watch::AuthorityHoldTimer::start("rotation.prepare");
                let taken = guard.take_prepared_rotation();
                let busy = guard.rotation_work_pending();
                (taken, busy)
            }
        };
        let work = match prepared {
            Ok(Some(work)) => work,
            Ok(None) => {
                if !stopping.load(Ordering::Acquire) {
                    if pending_busy {
                        // Active rotation waiting on a busy publication lane or
                        // retired-WAL drain: wake on barrier signal or bounded retry.
                        rotation_barrier.park(since, std::time::Duration::from_millis(10));
                    } else {
                        // Completely idle: pure event-driven wait with zero polling wakeups.
                        rotation_barrier.wait(since);
                    }
                }
                continue;
            }
            Err(_) => {
                if !stopping.load(Ordering::Acquire) {
                    rotation_barrier.park(since, std::time::Duration::from_millis(250));
                }
                continue;
            }
        };
        let (prepared, outcome) = match work {
            crate::engine::RotationWork::Fresh(mut prepared) => {
                let _encode = crate::fsync_stats::StageTimer::diagnostic(
                    crate::fsync_stats::STAGE_ROTATION_PREFIX_ENCODE,
                );
                // Trim any preallocated zero-tail from the sealed predecessor
                // WAL off-mutex (detached during `rotation.prepare`).
                if let Err(error) = prepared.trim_sealed_predecessor_wal() {
                    crate::engine_log::warn(
                        "rotation_checkpoint",
                        &format!("sealed predecessor WAL tail trim failed (non-fatal): {error}"),
                    );
                }
                // Encode outside the authority mutex (the take-scope guard
                // is already dropped): a parked `Deferred` pair skips this
                // step entirely, which is the whole point of the slot. The
                // next-generation WAL file is also pre-created here, off the
                // hold, shrinking the install's in-hold fsync chain.
                if let Err(error) = crate::engine::prestage_rotation_wal(&prepared) {
                    crate::engine_log::warn(
                        "rotation_checkpoint",
                        &format!(
                            "next-generation WAL pre-stage failed (install falls back to in-hold create): {error}"
                        ),
                    );
                }
                let outcome = crate::engine::encode_rotation_segments(&prepared);
                (prepared, outcome)
            }
            crate::engine::RotationWork::Deferred(prepared, outcome) => {
                if let Err(error) = crate::engine::prestage_rotation_wal(&prepared) {
                    crate::engine_log::warn(
                        "rotation_checkpoint",
                        &format!(
                            "next-generation WAL pre-stage failed (install falls back to in-hold create): {error}"
                        ),
                    );
                }
                (prepared, Ok(outcome))
            }
        };
        let waiting = crate::fsync_stats::StageTimer::diagnostic(
            crate::fsync_stats::STAGE_ROTATION_INSTALL_WAIT,
        );
        let mut guard = match crate::authority_admission::lock_authority_notifying(&database) {
            Ok(guard) => guard,
            Err(_) => return,
        };
        drop(waiting);
        let publication = {
            let _hold = crate::authority_watch::AuthorityHoldTimer::start("rotation.install");
            guard.prepare_rotation_publication(prepared, outcome)
        };
        drop(guard);
        let result = match publication {
            Ok(crate::engine::RotationPublication::Prepared(prepared)) => {
                let outcome = crate::engine::publish_rotation_publication(&prepared);
                let mut guard =
                    match crate::authority_admission::lock_authority_notifying(&database) {
                        Ok(guard) => guard,
                        Err(_) => return,
                    };
                let _hold = crate::authority_watch::AuthorityHoldTimer::start("rotation.install");
                guard.finish_rotation_publication(prepared, outcome)
            }
            Ok(crate::engine::RotationPublication::Complete(sequence)) => Ok(sequence),
            Err(error) => Err(error),
        };
        // A publication abandoned at its WAL cover is parked for retry,
        // exactly like a publication-lane deferral.
        let transient_defer = matches!(
            result.as_ref().err(),
            Some(error) if error.kind() == io::ErrorKind::WouldBlock
                || crate::wal::abandoned_uncovered(error)
        );
        // Drain retries are driver progress, not a reopened write lane.
        // Only publication or a terminal failure releases request waiters.
        if transient_defer {
            rotation_barrier.signal_install();
        } else {
            rotation_barrier.signal_completion();
        }
        if let Err(error) = result {
            if transient_defer {
                // A publication/defer round trip is ordinary flow control,
                // not a failure: re-probe promptly instead of parking the
                // lane behind an error backoff (2026-09-20 swarm-p99).
                if !stopping.load(Ordering::Acquire) {
                    std::thread::park_timeout(std::time::Duration::from_millis(5));
                }
            } else {
                crate::engine_log::error(
                    "rotation_checkpoint",
                    &format!("rotation checkpoint failed: {error}"),
                );
                if !stopping.load(Ordering::Acquire) {
                    std::thread::park_timeout(std::time::Duration::from_millis(250));
                }
            }
        }
    }
}

/// Thread owner for [`run_rotation_driver`].
pub(crate) struct RotationDriver {
    stopping: Arc<std::sync::atomic::AtomicBool>,
    rotation_barrier: std::sync::Arc<crate::rotation_barrier::RotationBarrier>,
    worker: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl RotationDriver {
    pub(crate) fn start(
        database: Arc<Mutex<AuthorityDatabase>>,
        rotation_barrier: std::sync::Arc<crate::rotation_barrier::RotationBarrier>,
    ) -> io::Result<Self> {
        {
            let mut guard = database
                .lock()
                .map_err(|_| io::Error::other("authority mutex poisoned"))?;
            guard.attach_rotation_driver()?;
            guard.attach_rotation_wakeup(std::sync::Arc::clone(&rotation_barrier))?;
        }
        let stopping = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let worker_stopping = Arc::clone(&stopping);
        let worker_barrier = std::sync::Arc::clone(&rotation_barrier);
        let worker = std::thread::Builder::new()
            .name("tofu-db-rotation".to_owned())
            .stack_size(512 * 1024)
            .spawn(move || run_rotation_driver(database, worker_stopping, worker_barrier))?;
        Ok(Self {
            stopping,
            rotation_barrier,
            worker: Mutex::new(Some(worker)),
        })
    }

    pub(crate) fn signal_stop(&self) {
        self.stopping
            .store(true, std::sync::atomic::Ordering::Release);
        self.rotation_barrier.signal_install();
        if let Ok(guard) = self.worker.lock() {
            if let Some(worker) = guard.as_ref() {
                worker.thread().unpark();
            }
        }
    }

    pub(crate) fn stop_and_join(&self) -> io::Result<()> {
        self.signal_stop();
        let worker = self
            .worker
            .lock()
            .map_err(|_| io::Error::other("rotation driver state poisoned"))?
            .take();
        if let Some(worker) = worker {
            worker.thread().unpark();
            worker
                .join()
                .map_err(|_| io::Error::other("rotation driver panicked"))?;
        }
        Ok(())
    }
}

/// Thread owner for [`run_pack_adoption_driver`].
pub(crate) struct PackAdoptionDriver {
    stopping: Arc<std::sync::atomic::AtomicBool>,
    blocks: Arc<crate::block::BlockStore>,
    worker: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl PackAdoptionDriver {
    pub(crate) fn start(database: Arc<Mutex<AuthorityDatabase>>) -> io::Result<Self> {
        let blocks = {
            let guard = database
                .lock()
                .map_err(|_| io::Error::other("authority mutex poisoned"))?;
            guard.block_store_shared()
        };
        let stopping = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let worker_stopping = Arc::clone(&stopping);
        let worker_blocks = Arc::clone(&blocks);
        let worker = std::thread::Builder::new()
            .name("tofu-db-pack-adopt".to_owned())
            .stack_size(512 * 1024)
            .spawn(move || {
                run_pack_adoption_driver_with_blocks(database, worker_blocks, worker_stopping)
            })?;
        Ok(Self {
            stopping,
            blocks,
            worker: Mutex::new(Some(worker)),
        })
    }

    pub(crate) fn signal_stop(&self) {
        self.stopping
            .store(true, std::sync::atomic::Ordering::Release);
        let _ = self.blocks.wake_background_packer();
        if let Ok(guard) = self.worker.lock() {
            if let Some(worker) = guard.as_ref() {
                worker.thread().unpark();
            }
        }
    }

    pub(crate) fn stop_and_join(&self) -> io::Result<()> {
        self.signal_stop();
        let worker = self
            .worker
            .lock()
            .map_err(|_| io::Error::other("pack adoption driver state poisoned"))?
            .take();
        if let Some(worker) = worker {
            worker.thread().unpark();
            worker
                .join()
                .map_err(|_| io::Error::other("pack adoption driver panicked"))?;
        }
        Ok(())
    }
}

pub use tofu_contracts::storage_protocol::derive_auth_token;

/// Graceful-stop WAL retirement on both engines (main authority + search
/// projection). The authority retires its window through the rotation
/// pipeline, into indexed history without materializing staged blocks, so
/// the stop costs the window's bytes, not one file per block
/// (`Engine::retire_wal_window_for_stop`). It merges no overlay: the WAL
/// already makes every delta durable, retirement carries unmerged deltas
/// into history like every online rotation, and the next open replays them
/// (`EntityDatabase::replay_overlay_deltas`). A full merge here cost 49.8 s
/// of a 90 s stop budget after a replayed reopen (2026-11-13). An empty
/// window is not an error; every real failure is logged and swallowed
/// because the worst case is the status quo: the next open replays the WAL.
pub(crate) fn checkpoint_wal_windows_for_fast_reopen(
    database: &Arc<Mutex<AuthorityDatabase>>,
    search_projection: Option<&Arc<Mutex<TurnSearchProjection>>>,
) {
    let checkpoint_authority = || {
        let mut guard = match database.lock() {
            Ok(guard) => guard,
            Err(_) => {
                crate::engine_log::warn(
                    "shutdown_checkpoint",
                    "authority mutex poisoned; skipping shutdown WAL checkpoint",
                );
                return;
            }
        };
        match crate::engine_log::lifecycle_step("shutdown_timing", "authority_checkpoint", || {
            guard.retire_wal_window_for_stop()
        }) {
            Ok(()) => {}
            Err(error) => {
                crate::engine_log::warn(
                    "shutdown_checkpoint",
                    &format!("authority shutdown checkpoint failed: {error}"),
                );
            }
        }
    };
    let Some(projection) = search_projection else {
        checkpoint_authority();
        return;
    };
    // Authority and search projection own disjoint directories and mutexes;
    // retiring both WAL windows concurrently halves shutdown checkpoint latency.
    std::thread::scope(|scope| {
        scope.spawn(move || {
            let mut guard = match projection.lock() {
                Ok(guard) => guard,
                Err(_) => {
                    crate::engine_log::warn(
                        "shutdown_checkpoint",
                        "search projection mutex poisoned; skipping its shutdown \
                         WAL checkpoint",
                    );
                    return;
                }
            };
            match crate::engine_log::lifecycle_step("shutdown_timing", "search_checkpoint", || {
                guard.checkpoint_wal_window_for_shutdown()
            }) {
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::InvalidInput => {}
                Err(error) => {
                    crate::engine_log::warn(
                        "shutdown_checkpoint",
                        &format!("search projection shutdown checkpoint failed: {error}"),
                    );
                }
            }
        });
        checkpoint_authority();
    });
}

/// Default online-backup location: a sibling of the authority directory so
/// the two paths are always disjoint (backup.rs `require_disjoint_paths`).
pub(crate) fn default_backup_dir(data_dir: &std::path::Path) -> io::Result<std::path::PathBuf> {
    let parent = data_dir.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "authority directory has no parent for the default backup directory",
        )
    })?;
    Ok(parent.join("backups").join("tofudb"))
}

/// The scheduler owner whose disabled backup task holds automatic online
/// backup epochs. A scope without a tenant serves no scheduler rows.
pub(crate) fn automatic_epoch_owner(
    scope: &AuthenticatedScope,
) -> Option<crate::online_backup::AutomaticEpochOwner> {
    scope
        .tenant_id
        .map(|tenant_id| crate::online_backup::AutomaticEpochOwner {
            tenant_id,
            owner_user_id: scope.owner_id,
        })
}

/// A watch of the owner's storage-reclaim task, which gates the online
/// collectors: one per collector, so each stops its own running epoch. A
/// scope without a tenant serves no scheduler rows and is never held.
pub(crate) fn reclaim_watch(
    database: &Arc<Mutex<AuthorityDatabase>>,
    scope: &AuthenticatedScope,
) -> io::Result<Option<Arc<crate::scheduler::SystemTaskWatch>>> {
    let Some(tenant_id) = scope.tenant_id else {
        return Ok(None);
    };
    let guard = database
        .lock()
        .map_err(|_| io::Error::other("authority mutex poisoned"))?;
    let authority: &AuthorityDatabase = &guard;
    Ok(Some(authority.system_task_holds().watch(
        authority,
        database,
        tenant_id,
        scope.owner_id,
        crate::generated_storage_v2::ONLINE_GC_SCHEDULER_SYSTEM_KEY,
    )))
}

#[cfg(unix)]
static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);

#[cfg(unix)]
extern "C" fn on_shutdown_signal(_: libc::c_int) {
    SHUTDOWN_REQUESTED.store(true, Ordering::Release);
}

#[cfg(unix)]
fn shutdown_requested() -> bool {
    SHUTDOWN_REQUESTED.load(Ordering::Acquire)
}

#[cfg(unix)]
type SignalHandler = libc::sighandler_t;

#[cfg(unix)]
fn install_signal_pair(
    install: &mut dyn FnMut(libc::c_int, SignalHandler) -> SignalHandler,
) -> io::Result<(SignalHandler, SignalHandler)> {
    let handler = on_shutdown_signal as *const () as SignalHandler;
    let previous_term = install(libc::SIGTERM, handler);
    if previous_term == libc::SIG_ERR {
        return Err(io::Error::last_os_error());
    }
    let previous_int = install(libc::SIGINT, handler);
    if previous_int == libc::SIG_ERR {
        let error = io::Error::last_os_error();
        let _ = install(libc::SIGTERM, previous_term);
        return Err(error);
    }
    Ok((previous_term, previous_int))
}

#[cfg(unix)]
struct ShutdownSignalInstallation {
    active: usize,
    previous_term: SignalHandler,
    previous_int: SignalHandler,
}

#[cfg(unix)]
static SHUTDOWN_SIGNAL_INSTALLATION: Mutex<Option<ShutdownSignalInstallation>> = Mutex::new(None);

#[cfg(unix)]
struct ShutdownSignalGuard;

#[cfg(unix)]
impl ShutdownSignalGuard {
    fn install() -> io::Result<Self> {
        let mut state = SHUTDOWN_SIGNAL_INSTALLATION
            .lock()
            .map_err(|_| io::Error::other("shutdown signal installation lock is poisoned"))?;
        if let Some(installation) = state.as_mut() {
            installation.active += 1;
            return Ok(Self);
        }
        let (previous_term, previous_int) =
            install_signal_pair(&mut |signum, handler| unsafe { libc::signal(signum, handler) })?;
        *state = Some(ShutdownSignalInstallation {
            active: 1,
            previous_term,
            previous_int,
        });
        Ok(Self)
    }

    fn requested(&self) -> bool {
        shutdown_requested()
    }
}

#[cfg(unix)]
impl Drop for ShutdownSignalGuard {
    fn drop(&mut self) {
        let Ok(mut state) = SHUTDOWN_SIGNAL_INSTALLATION.lock() else {
            return;
        };
        let should_restore = {
            let Some(installation) = state.as_mut() else {
                return;
            };
            installation.active = installation.active.saturating_sub(1);
            installation.active == 0
        };
        let Some(installation) = (if should_restore { state.take() } else { None }) else {
            return;
        };
        drop(state);
        unsafe {
            libc::signal(libc::SIGTERM, installation.previous_term);
            libc::signal(libc::SIGINT, installation.previous_int);
        }
    }
}

/// Non-Unix targets have no POSIX `SIGTERM`/`SIGINT` stop signal: the manager
/// stops the daemon by closing its control pipe (EOF) and, when the exit wait
/// expires, terminates the process. The guard stays a no-op so the startup
/// `requested` checks keep the same shape without installing a signal handler.
#[cfg(not(unix))]
struct ShutdownSignalGuard;

#[cfg(not(unix))]
impl ShutdownSignalGuard {
    fn install() -> io::Result<Self> {
        Ok(Self)
    }

    fn requested(&self) -> bool {
        false
    }
}

fn abort_if_shutdown_requested(requested: &dyn Fn() -> bool, step: &str) -> io::Result<()> {
    if requested() {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            format!("shutdown signal requested during startup ({step})"),
        ));
    }
    Ok(())
}

pub fn serve_supervised<R: Read + Send + 'static, W: Write>(
    config: DaemonConfig,
    parent_lease_reader: R,
    readiness_writer: &mut W,
) -> io::Result<LoopbackListenerMetrics> {
    let signals = ShutdownSignalGuard::install()?;
    #[cfg(all(test, unix))]
    let _serial = TEST_SIGNAL_LOCK
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    serve_supervised_with(config, parent_lease_reader, readiness_writer, || {
        signals.requested()
    })
}

fn serve_supervised_with<R: Read + Send + 'static, W: Write>(
    mut config: DaemonConfig,
    parent_lease_reader: R,
    readiness_writer: &mut W,
    requested_shutdown: impl Fn() -> bool,
) -> io::Result<LoopbackListenerMetrics> {
    if config.fastpath.is_some() && std::env::var_os("TOFU_DB_DISABLE_ONLINE_BACKGROUND").is_some()
    {
        return Err(invalid_input("native fastpath requires online replication"));
    }
    if let Some(fastpath) = config.fastpath.as_ref() {
        if config.backup_dir.is_some() {
            return Err(invalid_input("native fastpath owns its recovery shadow"));
        }
        if config.wal_durability != crate::wal::WalDurability::Strict {
            return Err(invalid_input(
                "native fastpath requires strict local durability",
            ));
        }
        if let Some(projection) = config.search_projection_dir.as_ref() {
            validate_projection_path(&fastpath.local_authority, projection)?;
        }
    }
    let fastpath_lease = match config.fastpath.as_ref() {
        None => None,
        Some(fastpath) => match fastpath.prepare(config.at_rest_key.clone()) {
            Ok(lease) => Some(lease),
            Err(error) => {
                let refusal = if config.fastpath_admission
                    == crate::fastpath::FastpathAdmission::Auto
                    && !crate::fastpath::relocation_is_fenced(&config.data_dir)
                {
                    crate::fastpath::admission_refusal(&error)
                } else {
                    None
                };
                let Some(refusal) = refusal else {
                    return Err(error);
                };
                // Bounded: the whole readiness line must stay within its cap.
                let declined = serde_json::json!({
                    "reason": refusal.reason,
                    "detail": refusal.detail.chars().take(480).collect::<String>(),
                });
                eprintln!(
                    "{}",
                    serde_json::json!({
                        "event": "native_fastpath_auto_declined",
                        "declined": declined,
                    })
                );
                config.fastpath_declined = Some(declined);
                config.fastpath = None;
                if !config.wal_durability_explicit {
                    config.wal_durability =
                        crate::resource_probe::automatic_wal_durability(&config.data_dir);
                }
                None
            }
        },
    };
    if let Some(lease) = fastpath_lease.as_ref() {
        if let Some(fastpath) = config.fastpath.as_mut() {
            fastpath.sync_interval_ms = Some(lease.interval.as_millis() as u64);
        }
        config.data_dir = lease.config.local_authority.clone();
        config.backup_dir = Some(lease.config.shadow_directory.clone());
        // Local commits have the strict native durability barrier. The durable
        // shadow has its separate, observable asynchronous snapshot loss window.
        config.wal_durability = crate::wal::WalDurability::Strict;
        let mut snapshot = config.resource_budget.snapshot;
        // Preserve the single launch CPU/memory probe and explicit overrides;
        // capacity admission separately observes the actual local disk.
        snapshot.volume_free_bytes = Some(fs2::available_space(&config.data_dir)?);
        config.resource_budget = DaemonResourceBudget::from_snapshot_with_volume_class(
            snapshot,
            Some(crate::resource_probe::volume_class(&config.data_dir)),
        );
        config.maintenance =
            MaintenanceSchedulerConfig::from_resource_budget(config.resource_budget);
    }
    abort_if_shutdown_requested(&requested_shutdown, "before authority open")?;
    let at_rest_key = config.at_rest_key.clone();
    let mut authority =
        crate::engine_log::lifecycle_step("startup_timing", "authority_open", || {
            AuthorityDatabase::open_with_key(&config.data_dir, at_rest_key)
        })?;
    abort_if_shutdown_requested(&requested_shutdown, "after authority open")?;
    // Probe-sized hot-data residency before any read traffic: the legacy
    // fixed defaults (32/16 MiB) thrash on large hosts, and every miss on a
    // network volume is a round trip (2026-09-22 incident).
    crate::engine_log::lifecycle_step("startup_timing", "configure_hot_data_caches", || {
        authority.configure_hot_data_caches(
            config.resource_budget.block_cache_bytes,
            config.resource_budget.entity_page_cache_bytes,
        )
    })?;
    authority.configure_resident_projections_budget(
        config.resource_budget.resident_projections_max_bytes,
    );
    // Probe-derived write-path budgets (overlay triggers, materialization
    // step, segment index cache) before any commit traffic.
    crate::engine_log::lifecycle_step("startup_timing", "configure_write_path_budgets", || {
        authority.configure_write_path_budgets(
            config.resource_budget.overlay_budget_bytes,
            config.resource_budget.overlay_wal_watermark_bytes,
            config.resource_budget.checkpoint_materialize_batch_bytes,
            config.resource_budget.payload_segment_cache_bytes,
        )
    })?;
    // Both tiers keep their acknowledgement contract while the physical WAL
    // write and the barrier move to the barrier driver's threads: every
    // connection's commits queue their frame under the authority mutex and
    // wait outside it, Strict for the worker's fsync (one fsync covers every
    // commit posted during it) and Normal for the writer thread's write (the
    // syncer's fsync stays the interval-bounded backstop). A slow write on the
    // volume therefore delays the responses that depend on it, never every
    // authority holder.
    if config.wal_durability == crate::wal::WalDurability::Normal {
        authority.set_wal_durability(config.wal_durability)?;
    }
    let (wal_barrier, wal_barrier_driver) =
        crate::engine_log::lifecycle_step("startup_timing", "wal_barrier_start", || {
            crate::wal::WalBarrierDriver::start_buffered(
                authority.wal_vfs()?,
                authority.wal_path()?,
                config.wal_durability,
                match config.wal_durability {
                    crate::wal::WalDurability::Strict => std::time::Duration::from_millis(1),
                    crate::wal::WalDurability::Normal => config.wal_flush_interval,
                },
                crate::wal::WalBarrierDriver::capacity_for_headroom(
                    config.resource_budget.snapshot.memory_headroom_bytes,
                ),
            )
        })?;
    crate::engine_log::lifecycle_step("startup_timing", "attach_wal_barrier", || {
        authority.attach_wal_barrier(&wal_barrier)
    })?;
    if let Some(tenant) = config.scope.tenant_id {
        crate::engine_log::lifecycle_step("startup_timing", "trash_migration_check", || {
            crate::conversation_header::trash_migration::require_no_pending(
                &authority,
                tenant,
                config.scope.owner_id,
            )
        })?;
    }
    let (authority_uuid, foreground_admissions, canonical_json_cache, decoded_chunk_cache) =
        crate::engine_log::lifecycle_step(
            "startup_timing",
            "configure_timer_live_capacity",
            || {
                let authority_uuid = authority.authority_uuid();
                authority
                    .configure_timer_live_capacity(config.resource_budget.timer_live_capacity)?;
                let foreground_admissions = authority.foreground_admissions();
                let canonical_json_cache = Some(authority.canonical_json_cache_observer());
                let decoded_chunk_cache = Some(authority.decoded_chunk_cache_observer());
                Ok((
                    authority_uuid,
                    foreground_admissions,
                    canonical_json_cache,
                    decoded_chunk_cache,
                ))
            },
        )?;
    crate::engine_log::lifecycle_step("startup_timing", "configure_blob_codecs", || {
        authority.configure_blob_codecs(config.resource_budget.snapshot)
    })?;
    let blob_codec_pool = Some(authority.blob_codec_pool_observer()?);
    let published_queries =
        crate::engine_log::lifecycle_step("startup_timing", "enable_published_queries", || {
            authority.enable_published_queries()
        })?;
    let database = Arc::new(Mutex::new(authority));
    let search_projection =
        crate::engine_log::lifecycle_step("startup_timing", "search_projection_prepare", || {
            config
                .search_projection_dir
                .as_ref()
                .map(|path| {
                    let projection = TurnSearchProjection::open_or_defer(
                        path,
                        config
                            .resource_budget
                            .search_projection_maximum_bytes_per_owner,
                        authority_uuid,
                    )?;
                    Ok::<_, io::Error>(Arc::new(Mutex::new(projection)))
                })
                .transpose()
        })?;
    abort_if_shutdown_requested(&requested_shutdown, "after search projection open")?;
    let authenticator = Arc::new(StorageV2Authenticator::new(
        &config.auth_token,
        config.scope,
    )?);
    let listener = LoopbackServer::bind(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        config.listener,
    )?;
    #[cfg(unix)]
    let (listener, unix_socket_path) =
        match unix_socket_path_for_authority(&config.data_dir, authority_uuid) {
            Ok(candidate) => match listener.with_unix_socket(candidate.clone()) {
                Ok(bound) => (bound, Some(candidate)),
                Err(_) => {
                    // Filesystems that disallow Unix sockets (e.g. some network
                    // mounts) cleanly continue serving loopback TCP.
                    let tcp_only = LoopbackServer::bind(
                        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
                        config.listener,
                    )?;
                    (tcp_only, None)
                }
            },
            Err(_) => (listener, None),
        };
    #[cfg(not(unix))]
    let unix_socket_path: Option<PathBuf> = None;
    abort_if_shutdown_requested(&requested_shutdown, "before readiness")?;
    let address = listener.local_addr()?;
    let parent_lease = ParentLeaseMonitor::spawn(parent_lease_reader)?;
    write_readiness(
        readiness_writer,
        address.port(),
        unix_socket_path.as_deref(),
        authority_uuid,
        &config,
        search_projection
            .as_ref()
            .is_some_and(|index| index.try_lock().is_ok_and(|index| index.available())),
    )?;
    // Bounded page-cache warm-up off the readiness path: sequential payload
    // reads convert cold network-volume fault-in into mount readahead so the
    // client's warm-up pass and first user reads complete in seconds.
    let _prefetch = crate::prefetch::start(config.data_dir.clone());
    // Packing staged blocks into payload segments costs an 8 MiB write +
    // fsync; doing it here keeps that latency off every rotation commit.
    // TOFU_DB_PACK_BYTES_PER_SECOND paces that write rate (0/unset =
    // unpaced): network mounts should set a rate strictly below the mount's
    // usable bandwidth so segment fsyncs never starve foreground round trips.
    let background_packer = if std::env::var_os("TOFU_DB_DISABLE_BACKGROUND_PACK").is_some() {
        None
    } else {
        let database = database
            .lock()
            .map_err(|_| io::Error::other("authority mutex poisoned"))?;
        match pack_pace_bytes_per_second_from_env() {
            // An explicit rate pins the fixed escape hatch.
            Some(pace_bytes_per_second) => {
                Some(database.start_background_packer_paced(pace_bytes_per_second)?)
            }
            // Unset: the adaptive feedback loop tiers the rate from
            // foreground latency; network volumes start paced, local ones
            // start unpaced and clamp down only on measured pain.
            None => {
                let start_rate = match crate::resource_probe::volume_class(&config.data_dir) {
                    crate::resource_probe::VolumeClass::Network => {
                        crate::background_pack::ADAPTIVE_NETWORK_START_BYTES_PER_SECOND
                    }
                    _ => None,
                };
                Some(database.start_background_packer_adaptive(start_rate)?)
            }
        }
    };
    let packer_observer = background_packer.as_ref().map(BackgroundPacker::observer);
    // Keep adoption off the starvation-prone maintenance cadence: the
    // dedicated driver publishes completed packs through the mutex-free
    // three-phase lane so the packer never stalls behind it.
    let adoption_driver = PackAdoptionDriver::start(Arc::clone(&database))?;
    // The rotation driver runs the bulk history-segment encoding of each
    // rotation outside the authority mutex; only the small checkpoint tail
    // (drain, final segment, CONTROL, swap, retire) stays inside.
    let rotation_barrier = std::sync::Arc::new(crate::rotation_barrier::RotationBarrier::new());
    let rotation_driver =
        RotationDriver::start(Arc::clone(&database), Arc::clone(&rotation_barrier))?;
    // The online collector reclaims dead blocks/segments in two-mark epochs
    // (docs/TOFUDB_ONLINE_GC.md); physical space is recovered without any
    // operator action and without ever blocking the foreground. The owner's
    // storage-reclaim task pauses both collectors at runtime.
    let online_gc_driver = if std::env::var_os("TOFU_DB_DISABLE_ONLINE_BACKGROUND").is_some() {
        None
    } else {
        Some(
            crate::authority_gc_online::OnlineGarbageCollectionDriver::start_with_hold(
                &database,
                AuthorityGarbageCollectionBudget::from_resource_budget(config.resource_budget),
                config.resource_budget.has_volume_pressure(),
                reclaim_watch(&database, &config.scope)?,
            )?,
        )
    };
    let online_gc_observer = online_gc_driver.as_ref().map(|driver| driver.observer());
    let search_gc_driver = if std::env::var_os("TOFU_DB_DISABLE_ONLINE_BACKGROUND").is_some() {
        None
    } else {
        search_projection
            .as_ref()
            .map(|projection| {
                crate::authority_gc_online::OnlineGarbageCollectionDriver::start_with_hold(
                    projection,
                    AuthorityGarbageCollectionBudget::from_resource_budget(config.resource_budget),
                    config.resource_budget.has_volume_pressure(),
                    reclaim_watch(&database, &config.scope)?,
                )
            })
            .transpose()?
    };

    // Seals pending transcript windows into immutable pages off the
    // foreground path; hydration reads pages instead of per-turn documents.
    let archive_seal_driver = if std::env::var_os("TOFU_DB_DISABLE_ONLINE_BACKGROUND").is_some() {
        None
    } else {
        Some(crate::transcript_archive::ArchiveSealDriver::start(
            &database,
            config.scope.tenant_id.unwrap_or(0),
            config.scope.owner_id,
        )?)
    };
    // The online backup driver anchors a checkpoint under a short hold and
    // copies incrementally off-mutex; `system.backup` rings its doorbell.
    let backup_dir = match config.backup_dir.clone() {
        Some(dir) => dir,
        None => default_backup_dir(&config.data_dir)?,
    };
    let online_backup_driver = if std::env::var_os("TOFU_DB_DISABLE_ONLINE_BACKGROUND").is_some() {
        None
    } else {
        Some(match fastpath_lease.as_ref() {
            Some(lease) => crate::online_backup::OnlineBackupDriver::start_fastpath(
                &database,
                backup_dir,
                config.at_rest_key.clone(),
                Arc::clone(lease),
            )?,
            None => crate::online_backup::OnlineBackupDriver::start(
                &database,
                backup_dir,
                config.at_rest_key.clone(),
                automatic_epoch_owner(&config.scope),
            )?,
        })
    };
    let online_backup_observer = online_backup_driver
        .as_ref()
        .map(|driver| driver.observer());
    // The authority-contention watch is the wedge detector: every other
    // health signal answers from observer handles and stays green while a
    // holder wedges the authority mutex; this one reports exactly the
    // continuous-contention window foreground requests experience. It is
    // not background work, so the online-background kill switch does not
    // apply.
    let authority_watch =
        crate::authority_watch::AuthorityContentionWatch::start(&database, foreground_admissions)?;
    let authority_watch_observer = Some(authority_watch.observer());
    // Register every index/GC owner before maintenance may start cold I/O.
    let maintenance = config
        .scope
        .tenant_id
        .map(|tenant_id| {
            MaintenanceScope::new(tenant_id, config.scope.owner_id).and_then(|scope| {
                MaintenanceScheduler::start_with_search(
                    Arc::clone(&database),
                    search_projection.clone(),
                    vec![scope],
                    config.maintenance,
                )
            })
        })
        .transpose()?;
    let maintenance_observer = maintenance.as_ref().map(MaintenanceScheduler::observer);
    let control_observers = crate::control_ops::ControlObservers {
        canonical_json_cache,
        wal_write_buffer: Some(wal_barrier.clone()),
        decoded_chunk_cache,
        blob_codec_pool,
        published_queries: Some(published_queries.observer()),
        listener: Some(listener.observer()),
        maintenance: maintenance_observer.clone(),
        packer: packer_observer.clone(),
        online_gc: online_gc_observer.clone(),
        search_gc: search_gc_driver.as_ref().map(|driver| driver.observer()),
        online_backup: online_backup_observer.clone(),
        authority_watch: authority_watch_observer.clone(),
        wal_durability: Some(match config.wal_durability {
            crate::wal::WalDurability::Strict => "strict",
            crate::wal::WalDurability::Normal => "normal",
        }),
        wal_flush_interval_milliseconds: Some(config.wal_flush_interval.as_millis() as u64),
        search_projection: search_projection.clone(),
        resource_budget: Some(resource_budget_json(
            &config,
            search_projection
                .as_ref()
                .is_some_and(|index| index.try_lock().is_ok_and(|index| index.available())),
        )),
    };
    // The run consumes both Arcs; the shutdown tail retires their WAL
    // windows afterwards, so keep one cheap clone of each alive.
    let database_for_shutdown = Arc::clone(&database);
    let search_projection_for_shutdown = search_projection.clone();
    let result = listener.run_with_published_queries(
        database,
        search_projection,
        authenticator,
        FrameAdmissionBudget::new(config.resource_budget.maximum_frame_bytes)?,
        AuthorityGarbageCollectionBudget::from_resource_budget(config.resource_budget),
        Some(wal_barrier.clone()),
        control_observers,
        rotation_barrier,
        Some(published_queries),
        || {
            if requested_shutdown() {
                return Ok(false);
            }
            if let Some(observer) = maintenance_observer.as_ref() {
                observer.require_healthy()?;
            }
            if let Some(observer) = packer_observer.as_ref() {
                observer.require_healthy()?;
            }
            if requested_shutdown() {
                return Ok(false);
            }
            parent_lease.poll_alive()
        },
    );
    // Signal every driver to stop in parallel before joining any of them so
    // background threads unwind concurrently instead of serially.
    if let Some(driver) = maintenance.as_ref() {
        driver.signal_stop();
    }
    if let Some(driver) = online_gc_driver.as_ref() {
        driver.signal_stop();
    }
    if let Some(driver) = search_gc_driver.as_ref() {
        driver.signal_stop();
    }
    if let Some(driver) = archive_seal_driver.as_ref() {
        driver.signal_stop();
    }
    if let Some(driver) = online_backup_driver.as_ref() {
        driver.signal_stop();
    }
    authority_watch.signal_stop();
    if let Some(driver) = background_packer.as_ref() {
        driver.signal_stop();
    }
    adoption_driver.signal_stop();
    rotation_driver.signal_stop();

    let maintenance_result = maintenance
        .as_ref()
        .map(|driver| {
            crate::engine_log::lifecycle_step("shutdown_timing", "maintenance", || {
                driver.stop_and_join()
            })
        })
        .transpose();
    // Stop the collector before the shutdown retirement tail so its
    // try_lock holds never contend with the final retirement.
    let online_gc_result = online_gc_driver
        .map(|driver| {
            crate::engine_log::lifecycle_step("shutdown_timing", "online_gc", || {
                driver.stop_and_join()
            })
        })
        .transpose();
    let search_gc_result = search_gc_driver
        .map(|driver| {
            crate::engine_log::lifecycle_step("shutdown_timing", "search_gc", || {
                driver.stop_and_join()
            })
        })
        .transpose();
    let archive_seal_result = archive_seal_driver
        .map(|driver| {
            crate::engine_log::lifecycle_step("shutdown_timing", "archive_seal", || {
                driver.stop_and_join()
            })
        })
        .transpose();
    let online_backup_result = online_backup_driver
        .map(|driver| {
            crate::engine_log::lifecycle_step("shutdown_timing", "online_backup", || {
                driver.stop_and_join()
            })
        })
        .transpose();
    // Stop the watch with the other drivers; it holds nothing, so its
    // bounded join never stalls the shutdown tail.
    let authority_watch_result =
        crate::engine_log::lifecycle_step("shutdown_timing", "authority_watch", || {
            authority_watch.stop_and_join()
        });
    let packer_result = background_packer
        .as_ref()
        .map(|driver| {
            crate::engine_log::lifecycle_step("shutdown_timing", "background_packer", || {
                driver.stop_and_join()
            })
        })
        .transpose();
    let adoption_result = crate::engine_log::lifecycle_step("shutdown_timing", "adoption", || {
        adoption_driver.stop_and_join()
    });
    let rotation_result = crate::engine_log::lifecycle_step("shutdown_timing", "rotation", || {
        rotation_driver.stop_and_join()
    });
    let parent_result = parent_lease.join_if_finished();
    // Every writer lane except the group barrier is now quiescent. Retire
    // both engines' active WAL windows BEFORE joining the barrier driver:
    // the retirement's publication waits on that barrier, and joining it
    // first made every overlay-enabled shutdown pay the 30 s barrier-wait
    // deadline ("WAL barrier wait exceeded its deadline").
    // Boot-time WAL replay of the pre-shutdown window (tens of MiB on a
    // network mount) was the dominant startup cost. Best-effort — any
    // failure only means the next boot replays exactly what it replays
    // today, and a hard kill never reaches here.
    checkpoint_wal_windows_for_fast_reopen(
        &database_for_shutdown,
        search_projection_for_shutdown.as_ref(),
    );
    if let Some(tenant) = config.scope.tenant_id {
        let _ =
            crate::engine_log::lifecycle_step("shutdown_timing", "trash_migration_hints", || {
                if let Ok(guard) = database_for_shutdown.lock() {
                    crate::conversation_header::trash_migration::record_pending_check_page_hints(
                        &guard,
                        tenant,
                        config.scope.owner_id,
                    );
                }
                Ok(())
            });
    }
    let _barrier_result = wal_barrier_driver.stop_and_join();
    if std::env::var_os("TOFU_DB_FSYNC_STATS").is_some() {
        eprintln!("fsync_stats: {}", crate::fsync_stats::report());
        eprintln!(
            "resource_exhaustion_reasons: {:?}",
            crate::resource_exhaustion::resource_exhaustion_snapshot()
        );
        eprintln!("stage_stats:\n{}", crate::fsync_stats::stage_report());
        eprintln!(
            "component_stage_stats:\n{}",
            crate::fsync_stats::component_stage_report()
        );
        eprintln!(
            "packer_metrics: {:?}",
            background_packer.as_ref().map(BackgroundPacker::metrics)
        );
        eprintln!(
            "maintenance_metrics: {:?}",
            maintenance_observer
                .as_ref()
                .map(|observer| observer.metrics())
        );
        eprintln!("listener_metrics: {result:?}");
    }
    let listener_metrics = result?;
    maintenance_result?;
    online_gc_result?;
    search_gc_result?;
    archive_seal_result?;
    online_backup_result?;
    authority_watch_result?;
    packer_result?;
    adoption_result?;
    rotation_result?;
    parent_result?;
    Ok(listener_metrics)
}

/// The probe-derived launch budgets, shared verbatim by the readiness
/// envelope and the authenticated `system.health`/`system.metrics` control
/// operations so every observation surface reports the same numbers.
pub(crate) fn resource_budget_json(
    config: &DaemonConfig,
    search_projection_available: bool,
) -> serde_json::Value {
    let resource_budget = config.resource_budget;
    let maintenance = config.maintenance;
    let registered_maintenance_scopes = usize::from(config.scope.tenant_id.is_some());
    let search_projection_configured = config.search_projection_dir.is_some();
    let authority_gc = AuthorityGarbageCollectionBudget::from_resource_budget(resource_budget);
    serde_json::json!({
        "logicalCpus": resource_budget.snapshot.logical_cpus,
        "memoryCapacityBytes": resource_budget.snapshot.memory_capacity_bytes,
        "memoryHeadroomBytes": resource_budget.snapshot.memory_headroom_bytes,
        "volumeFreeBytes": resource_budget.snapshot.volume_free_bytes,
        "minimumWritableVolumeFreeBytes": MIN_WRITABLE_VOLUME_FREE_BYTES,
        "maximumConnections": resource_budget.maximum_connections,
        "maximumFrameBytes": resource_budget.maximum_frame_bytes,
        "eventBatchComposition": crate::indexed_stream::event_batch_composition_budget(),
        "embeddedRequestMemoryBytes": resource_budget.embedded_request_memory_bytes(),
        "connectionStackBytes": resource_budget.connection_stack_bytes,
        "sessionIoTimeoutMilliseconds": config.listener.io_timeout.as_millis(),
        "sessionIdleTimeoutMilliseconds": config.listener.idle_timeout.as_millis(),
        "searchProjectionMaximumBytesPerOwner": resource_budget.search_projection_maximum_bytes_per_owner,
        "timerLiveCapacity": resource_budget.timer_live_capacity,
        "blockCacheBytes": resource_budget.block_cache_bytes,
        "canonicalJsonProofCacheBytes": resource_budget.block_cache_bytes / crate::canonical_json_bytes::cache::HOT_CACHE_BUDGET_DIVISOR,
        "wholeBlobProofCacheBytes": resource_budget.block_cache_bytes / crate::blob::decode_cache::whole_cache_budget_divisor(),
        "decodedBlobChunkCacheBytes": resource_budget.block_cache_bytes / crate::blob::decode_cache::HOT_CACHE_BUDGET_DIVISOR,
        "entityPageCacheBytes": resource_budget.entity_page_cache_bytes,
        "residentProjectionsMaxBytes": resource_budget.resident_projections_max_bytes,
        "overlayBudgetBytes": resource_budget.overlay_budget_bytes,
        "overlayWalWatermarkBytes": resource_budget.overlay_wal_watermark_bytes,
        "checkpointMaterializeBatchBytes": resource_budget.checkpoint_materialize_batch_bytes,
        "payloadSegmentCacheBytes": resource_budget.payload_segment_cache_bytes,
        "searchProjectionConfigured": search_projection_configured,
        "searchProjectionAvailable": search_projection_available,
        "leanFallback": resource_budget.used_lean_fallback,
        "maximumMaintenanceWorkers": usize::from(registered_maintenance_scopes > 0),
        "maximumMaintenanceScopes": maintenance.maximum_scopes(),
        "registeredMaintenanceScopes": registered_maintenance_scopes,
        "maintenanceIdleIntervalMilliseconds": maintenance.idle_interval().as_millis(),
        "maintenanceWorkerStackBytes": maintenance.worker_stack_bytes(),
        "historyRetainedSegments": maintenance.history_retained_segments(),
        "authorityGcMaximumVictimBytes": authority_gc.maximum_victim_bytes,
        "authorityGcMaximumTemporaryBytes": authority_gc.maximum_temporary_bytes,
        "authorityGcMaximumBlocksPerRound": authority_gc.maximum_blocks_per_round,
        "authorityGcMaximumPayloadSegmentsScanned": MAX_AUTHORITY_GC_PAYLOAD_SEGMENTS_SCANNED,
        "authorityGcMaximumPayloadSegmentFilesScanned": MAX_AUTHORITY_GC_PAYLOAD_SEGMENT_FILES_SCANNED,
        "authorityGcMaximumOrphanPayloadSegmentFilesRemoved": MAX_AUTHORITY_GC_ORPHAN_PAYLOAD_SEGMENT_FILES_REMOVED,
        "authorityGcMinimumPayloadCompactionBlocks": MIN_AUTHORITY_GC_PAYLOAD_COMPACTION_BLOCKS,
        "authorityGcMaximumTemporaryBlockFilesRemoved": MAX_AUTHORITY_GC_TEMPORARY_BLOCK_FILES_REMOVED,
    })
}

// POSIX `sun_path` holds 104 bytes on macOS (108 on Linux); stay under 100 bytes.
#[cfg(unix)]
const UNIX_SOCKET_PATH_MAX_BYTES: usize = 100;

#[cfg(unix)]
fn prepare_unix_socket_path_in(base_dir: &Path, authority_uuid: uuid::Uuid) -> io::Result<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    // Always place the `0600` AF_UNIX socket inside a `0700` UID-verified local
    // temp directory keyed by UID and authority UUID so: (1) there is no
    // pre-chmod exposure window in shared temp storage, (2) `sun_path` stays
    // under the 100-byte POSIX budget, (3) network/FUSE data_dir mounts never
    // block socket creation, and (4) the readiness envelope never discloses the
    // authority's `data_dir`.
    let uid = crate::listener::current_uid()?;
    let short_id = &authority_uuid.simple().to_string()[..16];
    let dir = base_dir.join(format!("tofu-db-{uid}-{short_id}"));
    let sock = dir.join("s.sock");
    if sock.as_os_str().as_bytes().len() >= UNIX_SOCKET_PATH_MAX_BYTES {
        return Err(invalid_input(
            "tofu-db unix socket path exceeds sun_path budget",
        ));
    }
    crate::listener::ensure_private_unix_dir(&dir)?;
    Ok(sock)
}

#[cfg(unix)]
fn unix_socket_path_for_authority(
    _data_dir: &Path,
    authority_uuid: uuid::Uuid,
) -> io::Result<PathBuf> {
    prepare_unix_socket_path_in(&std::env::temp_dir(), authority_uuid)
}

fn write_readiness(
    writer: &mut impl Write,
    port: u16,
    unix_socket: Option<&Path>,
    authority_uuid: uuid::Uuid,
    config: &DaemonConfig,
    search_projection_available: bool,
) -> io::Result<()> {
    let mut payload = serde_json::json!({
        "type": "storage.ready",
        "authorityUuid": authority_uuid.to_string(),
        "protocol": PROTOCOL_VERSION,
        "port": port,
        "backend": "tofudb",
        "schemaId": STORAGE_SCHEMA_VERSION,
        "preAuthority": true,
        "walDurability": match config.wal_durability {
            crate::wal::WalDurability::Strict => "strict",
            crate::wal::WalDurability::Normal => "normal",
        },
        "walFlushIntervalMilliseconds": config.wal_flush_interval.as_millis(),
        "resourceBudget": resource_budget_json(config, search_projection_available),
        "nativeFastpath": config.fastpath,
        "nativeFastpathDeclined": config.fastpath_declined,
    });
    if let (Some(sock), Some(obj)) = (unix_socket, payload.as_object_mut()) {
        obj.insert(
            "unixSocket".to_owned(),
            serde_json::Value::String(sock.to_string_lossy().into_owned()),
        );
    }
    let mut encoded = serde_json::to_vec(&payload)
        .map_err(|error| io::Error::other(format!("encode tofu-db readiness: {error}")))?;
    if encoded.len() + 1 > MAX_READINESS_BYTES {
        return Err(io::Error::other("tofu-db readiness exceeded its bound"));
    }
    encoded.push(b'\n');
    writer.write_all(&encoded)?;
    writer.flush()
}

fn validate_projection_path(authority_dir: &Path, projection_dir: &Path) -> io::Result<()> {
    if !projection_dir.is_absolute() {
        return Err(invalid_input(
            "turn-search projection path must be absolute",
        ));
    }
    if projection_dir
        .components()
        .any(|component| matches!(component, Component::CurDir | Component::ParentDir))
    {
        return Err(invalid_input(
            "turn-search projection path must not contain traversal",
        ));
    }
    let authority = std::fs::canonicalize(authority_dir)?;
    // Resolve missing parents without writes, preserving canonical overlap checks.
    let mut ancestor = projection_dir;
    let mut missing_components = Vec::new();
    let projection = loop {
        match std::fs::canonicalize(ancestor) {
            Ok(mut resolved) => {
                for name in missing_components.iter().rev() {
                    resolved.push(name);
                }
                break resolved;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                match std::fs::symlink_metadata(ancestor) {
                    Ok(metadata) if metadata.file_type().is_symlink() => {
                        return Err(invalid_input(
                            "turn-search projection has an unresolved symlink",
                        ));
                    }
                    Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
                    _ => {}
                }
                let name = ancestor.file_name().ok_or_else(|| {
                    invalid_input("turn-search projection path must name a directory")
                })?;
                missing_components.push(name.to_os_string());
                ancestor = ancestor.parent().ok_or_else(|| {
                    invalid_input("turn-search projection path must have a persistent parent")
                })?;
            }
            Err(error) => return Err(error),
        }
    };
    if authority == projection
        || authority.starts_with(&projection)
        || projection.starts_with(&authority)
    {
        return Err(invalid_input(
            "turn-search projection must be outside the authority directory",
        ));
    }
    Ok(())
}

fn enforce_writable_volume(resource_budget: DaemonResourceBudget) -> io::Result<()> {
    if resource_budget.has_volume_pressure() {
        return Err(io::Error::new(
            io::ErrorKind::StorageFull,
            "tofu-db authority volume lacks two WAL windows of writable headroom",
        ));
    }
    Ok(())
}

/// The `storage.error` line a failed `serve` prints before it exits. Its code
/// is the supervisor's verdict: `database_integrity` is never retried as a
/// lease race, and `storage_full` (a full volume or exhausted quota) is a
/// start refusal the supervisor rechecks instead of counting as a crash.
pub fn serve_failure_envelope(error: &io::Error) -> serde_json::Value {
    let retryable = matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted | io::ErrorKind::TimedOut
    );
    let code = if error.kind() == io::ErrorKind::InvalidData {
        "database_integrity"
    } else if crate::vfs::is_storage_full(error) {
        "storage_full"
    } else {
        "database_unavailable"
    };
    serde_json::json!({
        "type": "storage.error", "protocol": crate::protocol::PROTOCOL_VERSION,
        "code": code, "retryable": retryable,
        "diagnostic": error.to_string().chars().take(500).collect::<String>(),
    })
}

struct ParentLeaseState {
    alive: AtomicBool,
    failure: Mutex<Option<(io::ErrorKind, String)>>,
}

struct ParentLeaseMonitor {
    state: Arc<ParentLeaseState>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl ParentLeaseMonitor {
    fn spawn(mut reader: impl Read + Send + 'static) -> io::Result<Self> {
        let state = Arc::new(ParentLeaseState {
            alive: AtomicBool::new(true),
            failure: Mutex::new(None),
        });
        let worker_state = Arc::clone(&state);
        let worker = thread::Builder::new()
            .name("tofu-db-parent-lease".to_owned())
            .stack_size(CONNECTION_STACK_BYTES / 2)
            .spawn(move || {
                let mut byte = [0_u8; 1];
                loop {
                    match reader.read(&mut byte) {
                        Ok(0) => break,
                        Ok(_) => {
                            record_parent_lease_failure(
                                &worker_state,
                                io::Error::new(
                                    io::ErrorKind::InvalidData,
                                    "tofu-db parent lease pipe must remain empty",
                                ),
                            );
                            break;
                        }
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(25));
                        }
                        Err(error) => {
                            record_parent_lease_failure(&worker_state, error);
                            break;
                        }
                    }
                }
                worker_state.alive.store(false, Ordering::Release);
            })?;
        Ok(Self {
            state,
            worker: Mutex::new(Some(worker)),
        })
    }

    fn poll_alive(&self) -> io::Result<bool> {
        if self.state.alive.load(Ordering::Acquire) {
            return Ok(true);
        }
        let failure = self
            .state
            .failure
            .lock()
            .map_err(|_| io::Error::other("tofu-db parent lease state is poisoned"))?;
        if let Some((kind, message)) = failure.as_ref() {
            return Err(io::Error::new(*kind, message.clone()));
        }
        Ok(false)
    }

    fn join_if_finished(&self) -> io::Result<()> {
        if self.state.alive.load(Ordering::Acquire) {
            return Ok(());
        }
        let worker = self
            .worker
            .lock()
            .map_err(|_| io::Error::other("tofu-db parent lease worker is poisoned"))?
            .take();
        if worker.is_some_and(|worker| worker.join().is_err()) {
            return Err(io::Error::other("tofu-db parent lease worker panicked"));
        }
        Ok(())
    }
}

fn record_parent_lease_failure(state: &ParentLeaseState, error: io::Error) {
    if let Ok(mut failure) = state.failure.lock() {
        *failure = Some((error.kind(), error.to_string()));
    }
}

fn invalid_input(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

/// Parse a `TOFU_DB_PACK_BYTES_PER_SECOND` value into a bounded pacing rate.
///
/// Accepts an integer bytes/sec, optionally with a binary unit suffix
/// (`KiB`/`MiB`/`GiB`, case-insensitive). `0` means unpaced. Returns `None`
/// when the value is not a non-negative integer rate.
fn parse_pack_pace_bytes_per_second(raw: &str) -> Option<u64> {
    const UNITS: [(&str, u64); 3] = [("kib", 1 << 10), ("mib", 1 << 20), ("gib", 1 << 30)];
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    let (digits, multiplier) = UNITS
        .iter()
        .find_map(|(suffix, unit)| {
            lower
                .strip_suffix(suffix)
                .map(|prefix| (prefix.trim(), *unit))
        })
        .unwrap_or((lower.as_str(), 1));
    digits
        .parse::<u64>()
        .ok()
        .and_then(|value| value.checked_mul(multiplier))
}

/// Resolve the packer's pacing rate without ever refusing storage startup.
///
/// The knob only throttles a background optimization; a malformed value
/// killing the boot sequence turns a tuning hint into an outage (and the
/// readiness envelope is already published by this point, so the supervisor
/// can only report an opaque health-preflight failure). Invalid values
/// degrade to the unpaced default and excessive ones clamp to the hard
/// ceiling, each with one stderr warning.
pub(crate) fn pack_pace_bytes_per_second_from_env() -> Option<u64> {
    let raw = std::env::var("TOFU_DB_PACK_BYTES_PER_SECOND").ok()?;
    match parse_pack_pace_bytes_per_second(&raw) {
        Some(rate) if rate <= crate::background_pack::MAX_PACK_PACE_BYTES_PER_SECOND => {
            Some(rate).filter(|rate| *rate > 0)
        }
        Some(_) => {
            crate::engine_log::warn(
                "config",
                "TOFU_DB_PACK_BYTES_PER_SECOND exceeds the 16 GiB/s ceiling; \
                 clamping to the ceiling",
            );
            Some(crate::background_pack::MAX_PACK_PACE_BYTES_PER_SECOND)
        }
        None => {
            crate::engine_log::warn(
                "config",
                &format!(
                    "ignoring invalid TOFU_DB_PACK_BYTES_PER_SECOND value {raw:?}; \
                     expected an integer bytes/sec with optional KiB/MiB/GiB suffix, or unset. \
                     Background packing falls back to the adaptive controller"
                ),
            );
            None
        }
    }
}

#[cfg(all(test, unix))]
static TEST_SIGNAL_LOCK: std::sync::RwLock<()> = std::sync::RwLock::new(());
#[cfg(all(test, unix))]
static TEST_SENTINEL_SIGNAL: AtomicBool = AtomicBool::new(false);

#[cfg(all(test, unix))]
extern "C" fn test_sentinel_signal(_: libc::c_int) {
    TEST_SENTINEL_SIGNAL.store(true, Ordering::SeqCst);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::generated_storage_v2::MAX_CONNECTION_REUSE_TARGET;
    use crate::resource_probe::LaunchResourceSnapshot;

    #[test]
    fn startup_stop_request_aborts_after_authority_open_before_projection_or_readiness() {
        let directory = tempfile::tempdir().unwrap();
        let authority = directory.path().join("authority");
        AuthorityDatabase::initialize(&authority).unwrap();
        let mut secret = [b'k'; 32];
        let config = DaemonConfig::new(&authority, 11, Some(7), &mut secret).unwrap();

        // The first admission check (before open) passes; the stop request
        // arrives while the authority open is in flight and must abort after
        // open, before any projection open or readiness publication.
        let checks = std::sync::atomic::AtomicUsize::new(0);
        let requested = || checks.fetch_add(1, Ordering::SeqCst) > 0;
        let mut readiness = Vec::new();
        let error = serve_supervised_with(
            config,
            io::Cursor::new(Vec::new()),
            &mut readiness,
            requested,
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert!(
            error.to_string().contains("after authority open"),
            "{error}"
        );
        assert!(readiness.is_empty());

        // A request already pending before startup refuses before opening.
        let mut secret = [b'k'; 32];
        let config = DaemonConfig::new(&authority, 11, Some(7), &mut secret).unwrap();
        let mut readiness = Vec::new();
        let error =
            serve_supervised_with(config, io::Cursor::new(Vec::new()), &mut readiness, || true)
                .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert!(
            error.to_string().contains("before authority open"),
            "{error}"
        );
        assert!(readiness.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn shutdown_handlers_record_signals_install_idempotently_and_restore_old_handlers() {
        let _exclusive = TEST_SIGNAL_LOCK
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        SHUTDOWN_REQUESTED.store(false, Ordering::SeqCst);
        TEST_SENTINEL_SIGNAL.store(false, Ordering::SeqCst);
        let sentinel = test_sentinel_signal as *const () as SignalHandler;
        let prior_term = unsafe { libc::signal(libc::SIGTERM, sentinel) };
        assert_ne!(prior_term, libc::SIG_ERR);

        let first = ShutdownSignalGuard::install().unwrap();
        assert!(!first.requested());
        // A repeated/concurrent installer shares the handler and never clears
        // an already-arrived request.
        let nested = ShutdownSignalGuard::install().unwrap();
        assert_eq!(unsafe { libc::raise(libc::SIGTERM) }, 0, "raise failed");
        assert!(first.requested(), "SIGTERM was not recorded");
        assert!(nested.requested());
        let repeated = ShutdownSignalGuard::install().unwrap();
        assert!(
            shutdown_requested(),
            "repeated installation cleared the pending stop request"
        );
        drop(repeated);
        assert!(first.requested());
        drop(nested);
        assert!(first.requested(), "still-installed guard lost the request");
        drop(first);

        // Restoring the saved handler means a later SIGTERM reaches the old one.
        assert!(!TEST_SENTINEL_SIGNAL.load(Ordering::SeqCst));
        assert_eq!(unsafe { libc::raise(libc::SIGTERM) }, 0);
        assert!(
            TEST_SENTINEL_SIGNAL.load(Ordering::SeqCst),
            "old SIGTERM handler was not restored"
        );
        unsafe {
            libc::signal(libc::SIGTERM, prior_term);
        }
        SHUTDOWN_REQUESTED.store(false, Ordering::SeqCst);
    }

    #[cfg(unix)]
    #[test]
    fn signal_installation_failure_is_reported_and_partial_install_is_rolled_back() {
        let mut calls = Vec::new();
        let mut install = |signum: libc::c_int, handler: SignalHandler| {
            calls.push((signum, handler));
            if signum == libc::SIGTERM {
                7
            } else {
                libc::SIG_ERR
            }
        };
        assert!(install_signal_pair(&mut install).is_err());
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[0].0, libc::SIGTERM);
        assert_eq!(calls[1].0, libc::SIGINT);
        assert_eq!(
            calls[2],
            (libc::SIGTERM, 7),
            "prior SIGTERM handler restored"
        );

        let mut term_failure_calls = 0;
        let mut install = |_: libc::c_int, _: SignalHandler| {
            term_failure_calls += 1;
            libc::SIG_ERR
        };
        assert!(install_signal_pair(&mut install).is_err());
        assert_eq!(term_failure_calls, 1);
    }

    #[cfg(unix)]
    #[test]
    fn concurrent_instances_share_one_signal_registration_without_clearing_each_other() {
        let _exclusive = TEST_SIGNAL_LOCK
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        SHUTDOWN_REQUESTED.store(false, Ordering::SeqCst);
        let main = ShutdownSignalGuard::install().unwrap();
        let (installed_tx, installed_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let worker = std::thread::spawn(move || {
            let guard = ShutdownSignalGuard::install().unwrap();
            installed_tx.send(()).unwrap();
            let _ = release_rx.recv();
            guard.requested()
        });
        installed_rx.recv().unwrap();
        assert_eq!(unsafe { libc::raise(libc::SIGTERM) }, 0);
        assert!(main.requested(), "main instance did not see SIGTERM");
        release_tx.send(()).unwrap();
        assert!(
            worker.join().unwrap(),
            "concurrent instance did not see SIGTERM"
        );
        // Dropping one instance must not restore the old handler while the
        // other still owns it, and must not clear the recorded request.
        let late = ShutdownSignalGuard::install().unwrap();
        assert!(late.requested());
        drop(late);
        SHUTDOWN_REQUESTED.store(false, Ordering::SeqCst);
        assert_eq!(unsafe { libc::raise(libc::SIGTERM) }, 0);
        assert!(
            main.requested(),
            "handler was restored despite active guard"
        );
        drop(main);
        SHUTDOWN_REQUESTED.store(false, Ordering::SeqCst);
    }

    #[cfg(unix)]
    #[test]
    fn parent_lease_eof_triggers_shutdown_without_sigkill() {
        let (reader, writer) = std::os::unix::net::UnixStream::pair().unwrap();
        let monitor = ParentLeaseMonitor::spawn(reader).unwrap();
        assert!(monitor.poll_alive().unwrap());
        drop(writer); // EOF = manager closed the control pipe
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while monitor.poll_alive().unwrap() {
            assert!(
                std::time::Instant::now() < deadline,
                "control-pipe EOF did not stop the parent lease monitor"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        monitor.join_if_finished().unwrap();
    }

    #[test]
    fn a_graceful_stop_retires_the_wal_window_into_indexed_history_without_materializing_staged_blocks(
    ) {
        // 2026-11-12 (GATE-PUBLISH-CARRY drill): the stop checkpoint materialized
        // every staged block of a 681 MB window under the authority mutex (at
        // the full catalog a segment rewrite or a loose file and fsync per
        // block) and did not finish in 13 minutes. Every online rotation
        // already retires a window into indexed history without materializing.
        use crate::vfs::{DeterministicVfs, Vfs};
        let vfs = Arc::new(DeterministicVfs::new(None));
        vfs.create_dir(Path::new("/data")).unwrap();
        vfs.sync_directory(Path::new("/")).unwrap();
        let dyn_vfs: Arc<dyn Vfs> = vfs.clone();
        let mut database =
            AuthorityDatabase::initialize_with_vfs(Path::new("/data"), dyn_vfs).unwrap();
        // As the stopped daemon's rotation driver left it.
        database.engine_mut_for_test().attach_rotation_driver();
        let payloads: Vec<Vec<u8>> = (0..64_u32)
            .map(|index| format!("staged at stop {index:04}").repeat(64).into_bytes())
            .collect();
        let ids: Vec<_> = payloads
            .iter()
            .map(|payload| database.commit_block_payload_for_test(payload).unwrap())
            .collect();
        let database = Arc::new(Mutex::new(database));
        checkpoint_wal_windows_for_fast_reopen(&database, None);
        let mut database = Arc::try_unwrap(database)
            .ok()
            .unwrap()
            .into_inner()
            .unwrap();
        let state = database.engine_mut_for_test().state().clone();
        assert_eq!(
            state.checkpoint_sequence, state.durable_sequence,
            "the stop left WAL to replay"
        );
        assert_eq!(
            vfs.read_directory(Path::new("/data/payload-segments"))
                .map_or(0, |entries| entries.len()),
            0,
            "the stop materialized staged blocks into a payload segment"
        );
        for id in &ids {
            let hex = id.to_hex();
            let loose = format!("/data/blocks/{}/{hex}.blk", &hex[..2]);
            assert!(
                vfs.metadata(Path::new(&loose)).is_err(),
                "the stop spilled {hex} loose"
            );
        }
        // Every acknowledged block reads after a crash and reopen.
        drop(database);
        vfs.crash().unwrap();
        let dyn_vfs: Arc<dyn Vfs> = vfs.clone();
        let reopened = AuthorityDatabase::open_with_vfs(Path::new("/data"), dyn_vfs).unwrap();
        for (id, payload) in ids.iter().zip(&payloads) {
            assert_eq!(&reopened.read_block_for_test(*id).unwrap(), payload);
        }
    }

    /// 2026-11-13 (GATE-R3 probe): the clean stop after a replayed reopen spent
    /// 49.8 s of its 90 s budget merging the overlay in full under the
    /// authority, and an overrun kill would replay the window again. The WAL
    /// already makes every delta durable and retirement carries unmerged
    /// deltas into history like every online rotation, so the stop merges
    /// nothing; the next open replays the deltas into the overlay.
    #[test]
    fn a_graceful_stop_leaves_the_unmerged_overlay_to_replay_instead_of_merging_it() {
        use crate::entity::EntityKey;
        use crate::vfs::{DeterministicVfs, Vfs};
        let vfs = Arc::new(DeterministicVfs::new(None));
        vfs.create_dir(Path::new("/data")).unwrap();
        vfs.sync_directory(Path::new("/")).unwrap();
        let dyn_vfs: Arc<dyn Vfs> = vfs.clone();
        let mut database =
            AuthorityDatabase::initialize_with_vfs(Path::new("/data"), dyn_vfs).unwrap();
        database.set_write_overlay_for_test(true);
        database.engine_mut_for_test().attach_rotation_driver();
        let key = |index: u32| EntityKey::new(7, 11, "records", &index.to_be_bytes()).unwrap();
        for index in 0..512_u32 {
            let mut transaction = database.begin(7, 11).unwrap();
            database
                .entity_put(&mut transaction, key(index), index.to_be_bytes().to_vec())
                .unwrap();
            database.commit(transaction).unwrap();
        }
        let pending = database.entity_overlay_entries_for_test();
        assert!(pending >= 512, "{pending}");
        let database = Arc::new(Mutex::new(database));
        checkpoint_wal_windows_for_fast_reopen(&database, None);
        let mut database = Arc::try_unwrap(database)
            .ok()
            .unwrap()
            .into_inner()
            .unwrap();
        assert_eq!(
            database.entity_overlay_entries_for_test(),
            pending,
            "the stop merged the overlay"
        );
        let state = database.engine_mut_for_test().state().clone();
        assert_eq!(
            state.checkpoint_sequence, state.durable_sequence,
            "the stop left WAL to replay"
        );
        drop(database);
        vfs.crash().unwrap();
        let dyn_vfs: Arc<dyn Vfs> = vfs.clone();
        let reopened = AuthorityDatabase::open_with_vfs(Path::new("/data"), dyn_vfs).unwrap();
        for index in [0_u32, 255, 511] {
            let mut read = reopened.begin(7, 11).unwrap();
            assert_eq!(
                reopened.entity_get(&mut read, &key(index)).unwrap(),
                Some(index.to_be_bytes().to_vec())
            );
        }
    }

    #[test]
    fn pack_pace_parsing_accepts_integers_and_binary_units() {
        assert_eq!(parse_pack_pace_bytes_per_second("0"), Some(0));
        assert_eq!(parse_pack_pace_bytes_per_second("1024"), Some(1024));
        assert_eq!(parse_pack_pace_bytes_per_second("64MiB"), Some(64 << 20));
        assert_eq!(parse_pack_pace_bytes_per_second("64mib"), Some(64 << 20));
        assert_eq!(
            parse_pack_pace_bytes_per_second(" 128 KiB "),
            Some(128 << 10)
        );
        assert_eq!(parse_pack_pace_bytes_per_second("1GiB"), Some(1 << 30));
        assert_eq!(parse_pack_pace_bytes_per_second(""), None);
        assert_eq!(parse_pack_pace_bytes_per_second("fast"), None);
        assert_eq!(parse_pack_pace_bytes_per_second("64MB"), None);
        assert_eq!(parse_pack_pace_bytes_per_second("-1"), None);
        assert_eq!(parse_pack_pace_bytes_per_second("1.5GiB"), None);
        assert_eq!(
            parse_pack_pace_bytes_per_second("18446744073709551615GiB"),
            None
        );
    }

    #[test]
    fn auth_derivation_is_bounded_domain_separated_and_redacted() {
        let secret = [b'x'; 32];
        let token = derive_auth_token(&secret).unwrap();
        assert_ne!(token, secret);
        assert_eq!(token, derive_auth_token(&secret).unwrap());
        assert!(derive_auth_token(&[b'x'; 31]).is_err());
        assert!(derive_auth_token(&[0xff; 32]).is_err());

        let directory = tempfile::tempdir().unwrap();
        let mut mutable_secret = secret;
        let config = DaemonConfig::new(directory.path(), 1, None, &mut mutable_secret).unwrap();
        assert_eq!(mutable_secret, [0; 32]);
        assert!(format!("{config:?}").contains("<redacted>"));
        assert!(!format!("{config:?}").contains(&format!("{token:?}")));

        let mut invalid_secret = [b'q'; 31];
        assert!(DaemonConfig::new(directory.path(), 1, None, &mut invalid_secret).is_err());
        assert_eq!(invalid_secret, [0; 31]);
    }

    #[test]
    fn supervised_serve_opens_existing_authority_and_emits_bounded_readiness() {
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path().join("authority");
        let authority_uuid = AuthorityDatabase::initialize(&data_dir)
            .unwrap()
            .authority_uuid();
        let mut secret = [b'y'; 32];
        let config = DaemonConfig::new(&data_dir, 11, Some(7), &mut secret).unwrap();
        let mut readiness = Vec::new();
        let metrics =
            serve_supervised(config, io::Cursor::new(Vec::new()), &mut readiness).unwrap();
        assert_eq!(metrics, LoopbackListenerMetrics::default());
        assert!(readiness.len() <= MAX_READINESS_BYTES);
        let document: serde_json::Value = serde_json::from_slice(&readiness).unwrap();
        assert_eq!(document["type"], "storage.ready");
        assert_eq!(document["authorityUuid"], authority_uuid.to_string());
        assert_eq!(document["protocol"], PROTOCOL_VERSION);
        assert_eq!(document["backend"], "tofudb");
        assert_eq!(document["preAuthority"], true);
        assert_eq!(
            document["resourceBudget"]["eventBatchComposition"]["contract"],
            crate::generated_storage_v2::NATIVE_EVENT_BATCH_COMPOSITION_CONTRACT
        );
        assert_eq!(
            document["resourceBudget"]["eventBatchComposition"]["maximumCarriedPayloadBytes"],
            crate::transaction::MAX_CARRIED_PAYLOAD_BYTES
        );
        assert!(document["port"].as_u64().unwrap() > 0);
        assert!(document["resourceBudget"]["maximumConnections"]
            .as_u64()
            .is_some_and(|value| (1..=MAX_CONNECTION_REUSE_TARGET as u64).contains(&value)));
        assert!(document["resourceBudget"]["maximumFrameBytes"]
            .as_u64()
            .is_some_and(|value| value >= 8 * 1024 * 1024));
        assert_eq!(document["resourceBudget"]["timerLiveCapacity"], 0);
        assert!(
            document["resourceBudget"]["searchProjectionMaximumBytesPerOwner"]
                .as_u64()
                .is_some_and(|value| (128 * 1024 * 1024..=4 * 1024 * 1024 * 1024).contains(&value))
        );
        assert_eq!(
            document["resourceBudget"]["searchProjectionConfigured"],
            false
        );
        assert_eq!(
            document["resourceBudget"]["searchProjectionAvailable"],
            false
        );
        assert_eq!(
            document["resourceBudget"]["minimumWritableVolumeFreeBytes"],
            MIN_WRITABLE_VOLUME_FREE_BYTES
        );
        assert_eq!(document["resourceBudget"]["maximumMaintenanceWorkers"], 1);
        assert_eq!(document["resourceBudget"]["registeredMaintenanceScopes"], 1);
        assert!(document["resourceBudget"]["maximumMaintenanceScopes"]
            .as_u64()
            .is_some_and(|value| (1..=64).contains(&value)));
    }

    #[test]
    fn supervised_serve_never_initializes_a_missing_authority() {
        let directory = tempfile::tempdir().unwrap();
        let missing = directory.path().join("missing");
        let mut secret = [b'z'; 32];
        let config = DaemonConfig::new(&missing, 1, None, &mut secret).unwrap();
        let mut readiness = Vec::new();
        assert!(serve_supervised(config, io::Cursor::new(Vec::new()), &mut readiness).is_err());
        assert!(readiness.is_empty());
        assert!(!missing.exists());
    }

    #[test]
    fn a_failed_serve_names_its_verdict_for_the_supervisor() {
        let pressure = enforce_writable_volume(DaemonResourceBudget::from_snapshot(
            LaunchResourceSnapshot {
                logical_cpus: Some(1),
                memory_capacity_bytes: Some(1024 * 1024 * 1024),
                memory_headroom_bytes: Some(512 * 1024 * 1024),
                volume_free_bytes: Some(MIN_WRITABLE_VOLUME_FREE_BYTES - 1),
            },
        ))
        .unwrap_err();
        for (error, code, retryable) in [
            (pressure, "storage_full", false),
            (
                io::Error::new(io::ErrorKind::QuotaExceeded, "Disk quota exceeded"),
                "storage_full",
                false,
            ),
            (
                io::Error::new(io::ErrorKind::InvalidData, "CONTROL checksum"),
                "database_integrity",
                false,
            ),
            (
                io::Error::new(io::ErrorKind::WouldBlock, "lease held"),
                "database_unavailable",
                true,
            ),
        ] {
            let envelope = serve_failure_envelope(&error);
            assert_eq!(
                (
                    envelope["type"].as_str(),
                    envelope["code"].as_str(),
                    envelope["retryable"].as_bool()
                ),
                (Some("storage.error"), Some(code), Some(retryable)),
                "{error}"
            );
            assert_eq!(envelope["diagnostic"], error.to_string());
        }
    }

    #[test]
    fn writable_daemon_refuses_observed_volume_pressure() {
        let budget = DaemonResourceBudget::from_snapshot(LaunchResourceSnapshot {
            logical_cpus: Some(1),
            memory_capacity_bytes: Some(1024 * 1024 * 1024),
            memory_headroom_bytes: Some(512 * 1024 * 1024),
            volume_free_bytes: Some(MIN_WRITABLE_VOLUME_FREE_BYTES - 1),
        });
        assert_eq!(
            enforce_writable_volume(budget).unwrap_err().kind(),
            io::ErrorKind::StorageFull
        );
    }

    #[test]
    fn search_projection_path_is_explicit_tenant_scoped_and_separate() {
        let directory = tempfile::tempdir().unwrap();
        let authority = directory.path().join("authority");
        let projection = directory.path().join("projection");
        AuthorityDatabase::initialize(&authority).unwrap();

        let mut no_tenant_secret = [b'p'; 32];
        assert!(
            DaemonConfig::new(&authority, 1, None, &mut no_tenant_secret)
                .unwrap()
                .with_search_projection_dir(&projection)
                .is_err()
        );

        let mut secret = [b'p'; 32];
        let config = DaemonConfig::new(&authority, 1, Some(1), &mut secret).unwrap();
        assert!(config.with_search_projection_dir(&authority).is_err());

        let mut secret = [b'p'; 32];
        let config = DaemonConfig::new(&authority, 1, Some(1), &mut secret).unwrap();
        assert!(config
            .with_search_projection_dir(&authority.join("projection"))
            .is_err());

        let mut secret = [b'p'; 32];
        let config = DaemonConfig::new(&authority, 1, Some(1), &mut secret).unwrap();
        assert!(config.with_search_projection_dir(&projection).is_ok());
    }

    #[test]
    fn supervised_serve_admits_deferred_search_before_immediate_parent_eof() {
        let directory = tempfile::tempdir().unwrap();
        let authority = directory.path().join("authority");
        let projection = directory.path().join("absent-parent/nested/projection");
        AuthorityDatabase::initialize(&authority).unwrap();
        let mut secret = [b's'; 32];
        let config = DaemonConfig::new(&authority, 11, Some(7), &mut secret)
            .unwrap()
            .with_search_projection_dir(&projection)
            .unwrap();
        let mut readiness = Vec::new();

        serve_supervised(config, io::Cursor::new(Vec::new()), &mut readiness).unwrap();

        let document: serde_json::Value = serde_json::from_slice(&readiness).unwrap();
        assert_eq!(
            document["resourceBudget"]["searchProjectionConfigured"],
            true
        );
        assert_eq!(
            document["resourceBudget"]["searchProjectionAvailable"],
            false
        );
    }
    #[cfg(unix)]
    #[test]
    fn missing_projection_parents_preserve_overlap_and_symlink_fences() {
        use std::os::unix::fs::symlink;
        let directory = tempfile::tempdir().unwrap();
        let authority = directory.path().join("authority");
        std::fs::create_dir(&authority).unwrap();
        let alias = directory.path().join("alias");
        symlink(&authority, &alias).unwrap();
        assert_eq!(
            validate_projection_path(&authority, &alias.join("missing/nested/index"))
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        assert!(!authority.join("missing").exists());
        let dangling = directory.path().join("dangling");
        symlink(directory.path().join("absent-target"), &dangling).unwrap();
        assert_eq!(
            validate_projection_path(&authority, &dangling.join("nested/index"))
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn unix_socket_path_uses_uid_scoped_private_subdir() {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};

        let uid = std::fs::metadata("/proc/self").unwrap().uid();
        let authority_uuid = uuid::Uuid::new_v4();
        let short_id = &authority_uuid.simple().to_string()[..16];
        let sock = unix_socket_path_for_authority(Path::new("/unused"), authority_uuid).unwrap();
        let parent = sock.parent().unwrap();
        assert_eq!(sock.file_name().and_then(|n| n.to_str()), Some("s.sock"));
        assert!(sock.as_os_str().as_bytes().len() < UNIX_SOCKET_PATH_MAX_BYTES);
        assert_eq!(
            parent.file_name().and_then(|n| n.to_str()),
            Some(format!("tofu-db-{uid}-{short_id}").as_str())
        );
        let meta = std::fs::symlink_metadata(parent).unwrap();
        assert!(meta.file_type().is_dir());
        assert_eq!(meta.uid(), uid);
        assert_eq!(meta.permissions().mode() & 0o777, 0o700);
        let _ = std::fs::remove_dir(parent);

        let base = tempfile::tempdir_in("/tmp").unwrap();
        let dir = base.path().join(format!("tofu-db-{uid}-{short_id}"));
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(prepare_unix_socket_path_in(base.path(), authority_uuid).is_err());
        assert_eq!(
            std::fs::symlink_metadata(&dir)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );

        let real = base.path().join("real");
        std::fs::create_dir(&real).unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::remove_dir(&dir).unwrap();
        symlink(&real, &dir).unwrap();
        assert!(prepare_unix_socket_path_in(base.path(), authority_uuid).is_err());

        let too_long = base.path().join("x".repeat(90));
        assert_eq!(
            prepare_unix_socket_path_in(&too_long, authority_uuid)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
    }
    /// A rotation driver that waits off-lock for the WAL barrier must recheck
    /// after reacquiring authority: bytes appended while it was parked (or
    /// while it waited to reacquire) otherwise land inside `rotation.prepare`
    /// as an in-hold fsync wait, stalling every foreground writer and
    /// producing `authority_hold rotation.prepare ... wal_barrier_wait` with
    /// `deadline_elapsed` bursts behind it.
    #[test]
    fn rotation_handover_wal_wait_restarts_after_new_bytes_arrive_during_reacquire() {
        use crate::entity::EntityKey;
        use crate::vfs::{DeterministicVfs, Vfs};
        let vfs = Arc::new(DeterministicVfs::new(None));
        vfs.create_dir(Path::new("/data")).unwrap();
        vfs.sync_directory(Path::new("/")).unwrap();
        let dyn_vfs: Arc<dyn Vfs> = vfs.clone();
        let mut database =
            AuthorityDatabase::initialize_with_vfs(Path::new("/data"), dyn_vfs).unwrap();
        let barrier = crate::wal::WalBarrier::default();
        database.attach_wal_barrier(&barrier).unwrap();
        let database = Arc::new(Mutex::new(database));
        let commit = |database: &Mutex<AuthorityDatabase>, label: &str| {
            let mut guard = crate::authority_admission::lock_authority_notifying(database).unwrap();
            let mut transaction = guard.begin(7, 11).unwrap();
            guard
                .entity_put(
                    &mut transaction,
                    EntityKey::new(7, 11, "records", label.as_bytes()).unwrap(),
                    label.as_bytes().to_vec(),
                )
                .unwrap();
            guard.commit(transaction).unwrap();
        };
        commit(&database, "first");
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (covered_tx, covered_rx) = std::sync::mpsc::channel();
        let waiter = {
            let database = Arc::clone(&database);
            std::thread::spawn(move || {
                let guard =
                    crate::authority_admission::lock_authority_notifying(&database).unwrap();
                started_tx.send(()).unwrap();
                let covered = await_rotation_handover_wal_covered(&database, guard)
                    .is_some_and(|guard| guard.rotation_handover_unsynced_wal().is_none());
                let _ = covered_tx.send(covered);
            })
        };
        // The waiter holds authority once this fires; taking it back below
        // waits until the waiter observed the pending WAL and dropped it.
        started_rx.recv().unwrap();
        {
            let mut guard =
                crate::authority_admission::lock_authority_notifying(&database).unwrap();
            // Release the waiter's first witness, then append more WAL bytes
            // while still holding authority so the reacquire finds them.
            barrier.sync_for_test(vfs.as_ref()).unwrap();
            let mut transaction = guard.begin(7, 11).unwrap();
            guard
                .entity_put(
                    &mut transaction,
                    EntityKey::new(7, 11, "records", b"late".as_slice()).unwrap(),
                    b"late".to_vec(),
                )
                .unwrap();
            guard.commit(transaction).unwrap();
        }
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            covered_rx.try_recv().is_err(),
            "waiter returned while newly appended WAL bytes were unsynced"
        );
        barrier.sync_for_test(vfs.as_ref()).unwrap();
        let covered = covered_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("waiter must finish after the barrier covers the late bytes");
        waiter.join().unwrap();
        assert!(covered, "waiter must return only with no unsynced WAL");
    }
}
