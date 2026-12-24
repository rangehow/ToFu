//! Authority-contention watchdog for the serving daemon.
//!
//! One dedicated `tofu-db-auth-watch` thread probes the authority mutex
//! with `try_lock` on a fixed cadence and tracks the longest CONTINUOUS
//! contention window — exactly what an admitted foreground request
//! experiences while queued behind a holder. It never blocks a request,
//! never takes the semantic layer, and its own hold is one immediate
//! acquire/release probe.
//!
//! Why this exists (2026-09-21 FUSE brownout): every other health signal
//! (listener, maintenance, packer, online drivers) answers from observer
//! handles and stayed green while one holder kept the authority mutex for
//! 13 minutes — a thread parked in uninterruptible mount I/O inside the
//! hold. Every foreground request, including snapshot-lane reads (their
//! pin registration needs one brief hold), died at its wire deadline until
//! an operator restarted the process. The watch converts that silent
//! wedge into an observable, classifier-clean signal: `system.health`
//! flips `ready` once continuous contention exceeds
//! [`AUTHORITY_WEDGE_THRESHOLD`], and the supervisor's existing liveness
//! path recycles the daemon inside seconds. Every engine phase is
//! crash-safe at any interruption point, so recycling a wedged holder is
//! the designed recovery, never data loss.
//!
//! Under sustained load the mutex can change hands between every probe
//! without ever appearing free at the sampling instants. Foreground lock
//! acquisitions publish an authority-local counter; advancing that counter
//! proves handoff and resets contention. A single stuck holder cannot advance
//! it. Poisoning always stays unhealthy regardless of recent progress.

use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, TryLockError};
use std::time::{Duration, Instant};

use crate::authority::AuthorityDatabase;

// Fixed diagnostic vocabulary: no caller identity, request payload or dynamic
// operation labels. Metrics aggregate completed holds across this process;
// they are not a per-authority correlation or a health/admission decision.
#[derive(Clone, Copy)]
#[repr(u8)]
enum BackgroundHold {
    RotationPrepare,
    RotationInstall,
    PackPrepare,
    PackInstall,
    OverlayCapture,
    OverlayPublish,
    MaintenanceRound,
    HistoryInstall,
    SearchPrepare,
    SearchAcknowledge,
    SearchActivation,
    SearchBackfill,
    SearchDirtyList,
    ArchiveCapture,
    ArchivePublish,
    RotationPartial,
    RotationHandover,
    SearchActivationCapture,
}
const BACKGROUND_HOLDS: [(BackgroundHold, &str); 18] = [
    (BackgroundHold::RotationPrepare, "rotation.prepare"),
    (BackgroundHold::RotationInstall, "rotation.install"),
    (BackgroundHold::PackPrepare, "pack.prepare"),
    (BackgroundHold::PackInstall, "pack.install"),
    (BackgroundHold::OverlayCapture, "overlay.capture"),
    (BackgroundHold::OverlayPublish, "overlay.publish"),
    (BackgroundHold::MaintenanceRound, "maintenance.round"),
    (BackgroundHold::HistoryInstall, "history.install"),
    (BackgroundHold::SearchPrepare, "search.prepare"),
    (BackgroundHold::SearchAcknowledge, "search.acknowledge"),
    (BackgroundHold::SearchActivation, "search.activation"),
    (BackgroundHold::SearchBackfill, "search.backfill"),
    (BackgroundHold::SearchDirtyList, "search.dirty-list"),
    (BackgroundHold::ArchiveCapture, "archive.capture"),
    (BackgroundHold::ArchivePublish, "archive.publish"),
    (BackgroundHold::RotationPartial, "rotation.partial"),
    (BackgroundHold::RotationHandover, "rotation.handover"),
    (
        BackgroundHold::SearchActivationCapture,
        "search.activation-capture",
    ),
];
fn background_hold(operation: &str) -> Option<BackgroundHold> {
    BACKGROUND_HOLDS
        .iter()
        .find_map(|(hold, name)| (*name == operation).then_some(*hold))
}

/// Fixed phase vocabulary of an attributed hold, in `HOLD_PHASE_NAMES` order.
/// Each instrumented stage that runs inside the hold charges its exclusive
/// time to one phase; time outside every instrumented stage is `Other`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub(crate) enum HoldPhase {
    Decode,
    Execute,
    Read,
    Stage,
    Validate,
    Journal,
    Sync,
    Apply,
    Merge,
    Retention,
    Publish,
    Wait,
    Other,
}
pub(crate) const HOLD_PHASE_NAMES: [&str; 13] = [
    "decode",
    "execute",
    "read",
    "stage",
    "validate",
    "journal",
    "sync",
    "apply",
    "merge",
    "retention",
    "publish",
    "wait",
    "other",
];

/// The phase a stage charges, or None when it inherits its enclosing span's
/// phase (generic writes, wrappers, counters). Physical reads, fsyncs and
/// waits keep their own phase whatever their purpose.
pub(crate) fn hold_phase_of_stage(stage: usize) -> Option<HoldPhase> {
    use crate::fsync_stats::*;
    use crate::request_profile as profile;
    Some(match stage {
        STAGE_SEMANTIC_TRANSACTION_COMPILE
        | STAGE_SEMANTIC_PAYLOAD_DECODE
        | STAGE_PROTOCOL_FRAME_AFTER_PREFIX
        | STAGE_PROTOCOL_FRAME_DECODE
        | STAGE_EMBEDDED_ENVELOPE_DECODE
        | STAGE_EMBEDDED_PAYLOAD_VALIDATE
        | STAGE_EMBEDDED_NUMERIC_COMPATIBILITY
        | STAGE_EMBEDDED_VALUE_FALLBACK
        | STAGE_EMBEDDED_PAYLOAD_PROOF
        | profile::PARALLEL_COMPILE => HoldPhase::Decode,
        STAGE_SEMANTIC
        | STAGE_IR_STEPS
        | STAGE_COMMAND_EXECUTE
        | STAGE_PARALLEL_PREPARE
        | STAGE_TURN_EVENT_LOAD
        | STAGE_TURN_EVENT_PROJECTION
        | STAGE_TURN_EVENT_STORE
        | STAGE_TA_CLAIMS
        | STAGE_TA_HEADER
        | STAGE_TA_LANE_READS
        | STAGE_TA_PROJECTION
        | STAGE_TA_DOCUMENT
        | STAGE_TA_INDEXES
        | STAGE_TA_DIRTY
        | STAGE_TA_SYNC
        | STAGE_PROJECTION_HEAD_MATERIALIZE
        | STAGE_PROJECTION_HEAD_CHECKPOINT
        | STAGE_PROJECTION_HEAD_PATCH_APPLY
        | STAGE_DOCUMENT_VALUE_MATERIALIZE
        | STAGE_DOCUMENT_JSON_CANONICAL
        | STAGE_DOCUMENT_PROJECT_ENCODE
        | STAGE_DOCUMENT_JSON_FALLBACK
        | profile::QUERY_EXECUTE
        | profile::TURN_PUBLIC
        | profile::TURN_SNAPSHOT_ENCODE
        | profile::TURN_SNAPSHOT_WINDOW
        | profile::TURN_SNAPSHOT_ATTEMPTS => HoldPhase::Execute,
        STAGE_LOAD_NODE
        | STAGE_BLOCK_GET
        | STAGE_GET_PENDING
        | STAGE_GET_CACHE
        | STAGE_GET_UNCACHED_OK
        | STAGE_GET_UNCACHED_MISS
        | STAGE_OVERLAY_POINT
        | STAGE_OVERLAY_VIEW
        | STAGE_HISTORY_DECODE
        | STAGE_HISTORY_LOOKUP
        | STAGE_HISTORY_RANGE
        | STAGE_PROJECTION_HEAD_PATCH_LOAD
        | STAGE_ENTITY_PAGE_SOURCE_READ
        | STAGE_ENTITY_PAGE_DECODE
        | STAGE_BLOCK_SHARED_READ
        | STAGE_BLOCK_CACHE_ACCESS
        | STAGE_BLOCK_HISTORY_RESOLVE
        | STAGE_BLOCK_HISTORY_SOURCE_OPEN
        | STAGE_BLOCK_HISTORY_SOURCE_READ
        | STAGE_BLOCK_CONTENT_VERIFY
        | STAGE_BLOCK_MATERIALIZED_RESOLVE
        | STAGE_BLOCK_LOOSE_READ
        | STAGE_BLOB_MANIFEST_OPEN
        | STAGE_BLOB_CHUNK_SOURCE
        | STAGE_BLOB_CHUNK_DECODE
        | STAGE_BLOB_CHUNK_HASH
        | STAGE_BLOB_CONTENT_HASH
        | STAGE_BLOB_BUFFER_COLLECT
        | STAGE_BLOB_CHUNK_CACHE_ACCESS
        | STAGE_BLOB_WHOLE_PROOF_LOOKUP
        | STAGE_BLOB_WHOLE_PROOF_DEPENDENCIES
        | STAGE_BLOB_WHOLE_PROOF_STORE
        | STAGE_PUBLISHED_READ_LOOKUP
        | STAGE_PUBLISHED_READ_PIN
        | STAGE_PUBLISHED_READ_CLONE
        | STAGE_ENTITY_POINT_PREPARE
        | STAGE_ENTITY_POINT_RESOLVE
        | STAGE_ENTITY_POINT_RETAIN
        | STAGE_PACK_FILTER
        | STAGE_PACK_FILTER_INCOMPLETE
        | STAGE_CATALOG_LOCATION_HIT
        | STAGE_CATALOG_LOCATION_ABSENT
        | STAGE_CATALOG_LOCATION_UNKNOWN
        | profile::VFS_OPEN
        | profile::VFS_READ
        | profile::VFS_METADATA
        | profile::VFS_DIRECTORY
        | profile::DOCUMENT_MATERIALIZE => HoldPhase::Read,
        STAGE_STORE_PAGE
        | STAGE_PUT_DEFERRED
        | STAGE_PUT_STAGE
        | STAGE_BLOB_ENCODE
        | STAGE_BLOB_STAGE
        | STAGE_PREPARED_BLOB_PUBLISH
        | STAGE_AUTHORITY_COMMIT_PRIVATE_BLOB_PUBLISH
        | STAGE_AUTHORITY_COMMIT_STREAM_PREPARE
        | profile::BLOB_CODEC_COMPRESS
        | profile::STREAM_SEGMENT_ENCODE
        | profile::STREAM_SEGMENT_FRESH_PUBLISH
        | STAGE_SPILL_REFERENCED_BLOCKS => HoldPhase::Stage,
        STAGE_AUTHORITY_COMMIT_VALIDATE_REBASE
        | STAGE_OVERLAY_VALIDATE_HEAD_VERSIONS
        | STAGE_OVERLAY_VALIDATE_ORIGINAL_BLIND_VERSIONS
        | STAGE_OVERLAY_VALIDATE_RANGE_WITNESSES
        | STAGE_OVERLAY_VALIDATE_PENDING_ONLY => HoldPhase::Validate,
        STAGE_ENGINE_COMMIT
        | STAGE_BUILDER
        | STAGE_ENCODE
        | STAGE_CARRIED
        | STAGE_WAL
        | STAGE_COMMIT_TAIL
        | STAGE_WRITE_ADMISSION
        | STAGE_WAL_INLINE_WRITE => HoldPhase::Journal,
        STAGE_WAL_BARRIER_WAIT | STAGE_WAL_BARRIER_SYNC | STAGE_CK_WAIT | profile::VFS_SYNC => {
            HoldPhase::Sync
        }
        STAGE_PREPARE | STAGE_APPLY | STAGE_TA_PREPARE_FAST => HoldPhase::Apply,
        STAGE_APPLY_BATCH
        | STAGE_CHECKPOINT_IF
        | STAGE_DRAIN_STEP
        | STAGE_STEP_CHUNK
        | STAGE_STEP_MANIFEST
        | STAGE_CK_MATERIALIZE
        | STAGE_CK_SEGMENTS
        | STAGE_CK_MANIFEST
        | STAGE_CK_WAL
        | STAGE_CK_CONTROL
        | STAGE_FLUSH_DIRTY
        | STAGE_CK_DRAIN
        | STAGE_CK_CLEAR
        | STAGE_CK_SWAP
        | STAGE_PACK_ADOPT
        | STAGE_HISTORY_STAGE
        | STAGE_CATALOG_PUBLISH
        | STAGE_CATALOG_WRITE
        | STAGE_CATALOG_INSTALL
        | STAGE_CATALOG_CONTROL
        | STAGE_TA_PREPARE_MERGE
        | STAGE_OVERLAY_REPLAY
        | STAGE_OVERLAY_SELECT
        | STAGE_OVERLAY_CARRY_BUDGET
        | STAGE_OVERLAY_PUBLISH
        | STAGE_CHECKPOINT_TOTAL
        | STAGE_OVERLAY_PREPARE_CAPTURE
        | STAGE_OVERLAY_PREPARE_ENCODE
        | STAGE_OVERLAY_PREPARE_PUBLISH
        | STAGE_ROTATION_PREFIX_ENCODE
        | STAGE_ROTATION_WINDOW_CAPTURE
        | STAGE_ROTATION_WINDOW_ENCODE
        | STAGE_ROTATION_INSTALL_DIRTY_CONTROL
        | STAGE_ROTATION_INSTALL_WINDOW
        | STAGE_ROTATION_INSTALL_MANIFEST
        | STAGE_ROTATION_INSTALL_WAL
        | STAGE_ROTATION_INSTALL_CONTROL
        | STAGE_ROTATION_INSTALL_RELEASE
        | STAGE_ROTATION_GENERATION_HANDOVER
        | STAGE_ROTATION_PREDECESSOR_INSTALL => HoldPhase::Merge,
        STAGE_CK_REMOVE | STAGE_PACK_RETIRE | STAGE_RETENTION_PRUNE => HoldPhase::Retention,
        STAGE_TURN_EVENT_PUBLISH
        | STAGE_TA_RECEIPT
        | STAGE_TA_OUTBOX
        | STAGE_RECEIPT_ENCODE
        | STAGE_RECEIPT_COMPRESS
        | STAGE_AUTHORITY_COMMIT_INDEXES
        | STAGE_AUTHORITY_COMMIT_OUTBOX_CAPTURE
        | STAGE_IR_RESULT_EXTRACT
        | STAGE_IR_RECEIPT_RESPONSE_POLICY
        | STAGE_SEMANTIC_RESPONSE_VALIDATE
        | STAGE_EMBEDDED_RESPONSE_ENCODE
        | STAGE_EMBEDDED_ENVELOPE_BUILD
        | STAGE_PUBLISHED_READ_PUBLISH => HoldPhase::Publish,
        STAGE_AUTHORITY_WAIT
        | STAGE_ENTITY_PAGE_CACHE_READ_WAIT
        | STAGE_ENTITY_PAGE_CACHE_WRITE_WAIT
        | STAGE_BLOCK_PENDING_WAIT
        | STAGE_BLOCK_CACHE_WAIT
        | STAGE_BLOCK_HISTORY_SOURCE_WAIT
        | STAGE_PIN_REGISTRY_WAIT
        | STAGE_PARALLEL_SNAPSHOT_WAIT
        | STAGE_OVERLAY_PREPARE_BUDGET_WAIT
        | STAGE_ROTATION_PARK
        | STAGE_ROTATION_PREPARE_WAIT
        | STAGE_ROTATION_INSTALL_WAIT
        | STAGE_EMBEDDED_WAIT_RESPONSE
        | STAGE_EMBEDDED_QUEUE_WAIT
        | STAGE_BACKGROUND_PACK_WAKE
        | STAGE_LOOSE_SHARD_JOIN
        | profile::FIFO_WAIT
        | profile::MUTEX_WAIT
        | profile::BLOB_CODEC_WAIT => HoldPhase::Wait,
        _ => return None,
    })
}
struct HoldCounters {
    calls: AtomicU64,
    nanos: AtomicU64,
    maximum: AtomicU64,
}
impl HoldCounters {
    const fn new() -> Self {
        Self {
            calls: AtomicU64::new(0),
            nanos: AtomicU64::new(0),
            maximum: AtomicU64::new(0),
        }
    }
    fn record(&self, nanos: u64) {
        self.nanos.fetch_add(nanos, Ordering::Relaxed);
        self.maximum.fetch_max(nanos, Ordering::Relaxed);
        self.calls.fetch_add(1, Ordering::Relaxed);
    }
}
static HOLD_COUNTERS: [HoldCounters; BACKGROUND_HOLDS.len()] =
    [const { HoldCounters::new() }; BACKGROUND_HOLDS.len()];
pub(crate) fn hold_profile() -> serde_json::Value {
    if !crate::request_profile::enabled() {
        return serde_json::json!({"enabled": false});
    }
    let phases: Vec<_> = BACKGROUND_HOLDS
        .iter()
        .map(|(hold, name)| {
            let counters = &HOLD_COUNTERS[*hold as usize];
            serde_json::json!({"phase": name, "calls": counters.calls.load(Ordering::Relaxed),
            "totalNanos": counters.nanos.load(Ordering::Relaxed),
            "maximumNanos": counters.maximum.load(Ordering::Relaxed)})
        })
        .collect();
    serde_json::json!({"enabled": true, "contract": "tofudb.authority-holds/v1",
        "scope": "process lifetime; completed instrumented background holds; wall time, not CPU; counters may advance during snapshot; phases are not additive",
        "fixedCounterBytes": std::mem::size_of_val(&HOLD_COUNTERS),
        "archiveAcceptance":crate::transcript_archive::acceptance_profile(), "phases": phases})
}

/// A bounded-frequency diagnostic for completed slow authority holds. No user
/// payloads are recorded. The threshold limits one holder to at most one line
/// per second; a stuck holder remains visible through the independent watcher.
/// A reporting hold attributes its own thread's instrumented spans, so the line
/// names how its elapsed time split across the phases inside the hold.
pub(crate) struct AuthorityHoldTimer<'a> {
    operation: &'a str,
    started: Option<Instant>,
    warn: bool,
    hold: Option<BackgroundHold>,
    attribution: Option<crate::request_profile::HoldToken>,
}

impl<'a> AuthorityHoldTimer<'a> {
    pub(crate) fn start(operation: &'a str) -> Self {
        let attribution = crate::request_profile::begin_hold();
        Self {
            operation,
            started: Some(Instant::now()),
            warn: true,
            hold: if crate::request_profile::enabled() {
                background_hold(operation)
            } else {
                None
            },
            attribution,
        }
    }
}

impl<'a> AuthorityHoldTimer<'a> {
    /// Counter-only observer: no clock read or extra warning when disabled.
    pub(crate) fn probe(operation: &'a str) -> Self {
        let hold = if crate::request_profile::enabled() {
            background_hold(operation)
        } else {
            None
        };
        Self {
            operation,
            started: hold.map(|_| Instant::now()),
            warn: false,
            hold,
            attribution: None,
        }
    }
}

impl Drop for AuthorityHoldTimer<'_> {
    fn drop(&mut self) {
        let Some(started) = self.started else {
            return;
        };
        let elapsed = started.elapsed();
        let nanos = u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX);
        let reported = self.warn && elapsed >= Duration::from_secs(1);
        let attribution = self
            .attribution
            .take()
            .map(|token| crate::request_profile::finish_hold(token, nanos, reported));
        if let Some(hold) = self.hold {
            HOLD_COUNTERS[hold as usize].record(nanos);
        }
        if reported {
            crate::engine_log::warn(
                "authority_hold",
                &hold_message(self.operation, elapsed, attribution.as_ref()),
            );
        }
    }
}

fn milliseconds(nanos: u64) -> String {
    format!("{:.1}", nanos as f64 / 1e6)
}

/// `operation=<op> elapsed_ms=<n> phases=<phase>:<ms>,... stages=<stage>:<ms>,...`
/// Both lists are exclusive milliseconds in descending order; `phases` sums to
/// the elapsed time. A hold nested in another attributed hold on the same
/// thread prints no lists: the outer hold's line carries its spans. The
/// commit fields (`push_commit_fields`) follow the lists.
fn hold_message(
    operation: &str,
    elapsed: Duration,
    attribution: Option<&crate::request_profile::HoldReport>,
) -> String {
    let mut message = format!("operation={operation} elapsed_ms={}", elapsed.as_millis());
    let Some(report) = attribution else {
        return message;
    };
    let mut phases: Vec<_> = HOLD_PHASE_NAMES
        .iter()
        .zip(report.phases)
        .filter(|(_, nanos)| *nanos != 0)
        .collect();
    phases.sort_by_key(|entry| std::cmp::Reverse(entry.1));
    let list = |entries: &mut dyn Iterator<Item = (&str, u64)>| {
        entries
            .map(|(name, nanos)| format!("{name}:{}", milliseconds(nanos)))
            .collect::<Vec<_>>()
            .join(",")
    };
    message.push_str(" phases=");
    message.push_str(&list(
        &mut phases.into_iter().map(|(name, nanos)| (*name, nanos)),
    ));
    if !report.stages.is_empty() {
        message.push_str(" stages=");
        message.push_str(&list(&mut report.stages.iter().copied()));
    }
    push_commit_fields(&mut message, &report.commits);
    if report.invalid_spans != 0 {
        message.push_str(&format!(" invalid_spans={}", report.invalid_spans));
    }
    message
}

/// Entity commits: ` commit=<overlay|tree> [commits=<n>] writes=<n> delta_bytes=<n>
/// [structural=<retired|mounted|retired,mounted>]`, where `tree` means a
/// commit published a tree root instead of an overlay delta. Each tripped
/// bound: ` oversized=<overlay_envelope|carried_payload|overlay_envelope,carried_payload>`
/// (`overlay_delta_fits_envelope`, `MAX_CARRIED_PAYLOAD_BYTES`). Engine
/// commits: ` carried_bytes=<n> [spilled_blocks=<n>]`. Sums over the hold.
fn push_commit_fields(message: &mut String, commits: &crate::request_profile::HoldCommits) {
    use std::fmt::Write;
    if commits.entity_commits != 0 {
        let path = if commits.tree_commits == 0 {
            "overlay"
        } else {
            "tree"
        };
        let _ = write!(message, " commit={path}");
        if commits.entity_commits > 1 {
            let _ = write!(message, " commits={}", commits.entity_commits);
        }
        let _ = write!(
            message,
            " writes={} delta_bytes={}",
            commits.writes, commits.delta_bytes
        );
        let structural = match (commits.retired_ranges, commits.mounted_ranges) {
            (true, true) => "retired,mounted",
            (true, false) => "retired",
            (false, true) => "mounted",
            (false, false) => "",
        };
        if !structural.is_empty() {
            let _ = write!(message, " structural={structural}");
        }
    }
    let oversized = match (commits.over_overlay_envelope, commits.spills != 0) {
        (true, true) => "overlay_envelope,carried_payload",
        (true, false) => "overlay_envelope",
        (false, true) => "carried_payload",
        (false, false) => "",
    };
    if !oversized.is_empty() {
        let _ = write!(message, " oversized={oversized}");
    }
    if commits.engine_commits != 0 {
        let _ = write!(message, " carried_bytes={}", commits.carried_bytes);
        if commits.spills != 0 {
            let _ = write!(message, " spilled_blocks={}", commits.spilled_blocks);
        }
    }
}

/// Probe cadence. Cheap enough that 40 probes fit the wedge threshold;
/// slow enough that the probe itself is noise on the scheduler.
const WATCH_POLL_INTERVAL: Duration = Duration::from_millis(250);
/// Continuous-contention bound before the daemon reports itself wedged.
/// Twice the default foreground wire deadline (5 s): any single hold
/// longer than this has already failed every request that arrived during
/// it, so reporting (and supervisor recycling) is strictly better than
/// waiting for the holder.
pub const AUTHORITY_WEDGE_THRESHOLD: Duration = Duration::from_secs(10);
const WATCH_STACK_BYTES: usize = 256 * 1024;
/// Bounded stop join, mirroring the other drivers: the probe thread holds
/// nothing, so a slow exit never stalls shutdown.
const WATCH_STOP_JOIN_BUDGET: Duration = Duration::from_secs(2);

struct SharedState {
    /// Watch-base milliseconds of the current contention window's start;
    /// 0 means "not contended". Readers compute now - stored.
    contention_started_millis: AtomicU64,
    base: Instant,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Probe {
    Free,
    Busy,
    Poisoned,
}

impl SharedState {
    fn record_probe(&self, now: u64, probe: Probe, progressed: bool) {
        if matches!(probe, Probe::Free) || (matches!(probe, Probe::Busy) && progressed) {
            self.contention_started_millis.store(0, Ordering::Release);
        } else {
            let _ = self.contention_started_millis.compare_exchange(
                0,
                now.max(1),
                Ordering::AcqRel,
                Ordering::Acquire,
            );
        }
    }

    fn elapsed_millis(&self) -> u64 {
        self.base.elapsed().as_millis() as u64
    }

    fn contended_milliseconds_at(&self, now_millis: u64) -> u64 {
        let started = self.contention_started_millis.load(Ordering::Acquire);
        if started == 0 {
            return 0;
        }
        now_millis.saturating_sub(started)
    }

    fn contended_milliseconds(&self) -> u64 {
        self.contended_milliseconds_at(self.elapsed_millis())
    }
}

/// Cloneable read model for `system.health` / `system.metrics`.
#[derive(Clone)]
pub struct AuthorityContentionObserver {
    shared: Arc<SharedState>,
    stopped: Arc<AtomicBool>,
}

impl AuthorityContentionObserver {
    /// Milliseconds of the CURRENT continuous contention window (0 when
    /// the last probe acquired immediately).
    pub fn contended_milliseconds(&self) -> u64 {
        self.shared.contended_milliseconds()
    }

    /// Whether continuous contention has exceeded the wedge threshold.
    pub fn wedged(&self) -> bool {
        self.contended_milliseconds() >= AUTHORITY_WEDGE_THRESHOLD.as_millis() as u64
    }

    pub fn require_healthy(&self) -> io::Result<()> {
        if self.stopped.load(Ordering::Acquire) {
            return Err(io::Error::other(
                "authority contention watch stopped unexpectedly",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
impl AuthorityContentionObserver {
    /// Observer with a synthetic contention window, for health-payload
    /// tests that cannot construct an engine fixture.
    pub(crate) fn for_test(contended_milliseconds: u64) -> Self {
        // The base sits `contended_milliseconds` in the past and the window
        // starts 1 ms after it, so the observer reads ≈ the requested
        // window without depending on wall-clock setup order.
        let shared = Arc::new(SharedState {
            contention_started_millis: AtomicU64::new(0),
            base: Instant::now()
                .checked_sub(Duration::from_millis(contended_milliseconds))
                .unwrap_or_else(Instant::now),
        });
        if contended_milliseconds > 0 {
            shared.contention_started_millis.store(1, Ordering::Release);
        }
        Self {
            shared,
            stopped: Arc::new(AtomicBool::new(false)),
        }
    }
}

/// Dedicated watch thread. Started once per daemon next to the other
/// drivers; `stop_and_join` follows their bounded-join contract.
pub struct AuthorityContentionWatch {
    stop: Arc<AtomicBool>,
    done: Arc<(Mutex<bool>, Condvar)>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    observer: AuthorityContentionObserver,
    #[cfg(test)]
    probe_gate: Option<Arc<ProbeGate>>,
}

#[cfg(test)]
struct ProbeGate {
    state: Mutex<ProbeGateState>,
    cvar: Condvar,
}

#[cfg(test)]
#[derive(Default)]
struct ProbeGateState {
    requested: u64,
    completed: u64,
    last: Option<(Probe, u64)>,
    closed: bool,
}

#[cfg(test)]
impl ProbeGate {
    fn new() -> Self {
        Self {
            state: Mutex::new(ProbeGateState::default()),
            cvar: Condvar::new(),
        }
    }

    fn wait_for_request(&self, stop: &AtomicBool) -> bool {
        let guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let guard = self
            .cvar
            .wait_while(guard, |state| {
                !state.closed && !stop.load(Ordering::Acquire) && state.requested == state.completed
            })
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        !guard.closed && !stop.load(Ordering::Acquire)
    }

    fn publish(&self, probe: Probe, started: u64) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.completed += 1;
        guard.last = Some((probe, started));
        self.cvar.notify_all();
    }

    fn step(&self) -> (Probe, u64) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.requested += 1;
        let target = guard.requested;
        self.cvar.notify_all();
        let guard = self
            .cvar
            .wait_while(guard, |state| !state.closed && state.completed < target)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert_eq!(
            guard.completed, target,
            "watch thread closed before completing probe"
        );
        guard.last.expect("completed probe must publish result")
    }

    fn close(&self) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.closed = true;
        self.cvar.notify_all();
    }
}

struct WatchExitSignal(Arc<(Mutex<bool>, Condvar)>);

impl Drop for WatchExitSignal {
    fn drop(&mut self) {
        let (done, cvar) = &*self.0;
        *done.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = true;
        cvar.notify_all();
    }
}

impl AuthorityContentionWatch {
    pub fn start(
        database: &Arc<Mutex<AuthorityDatabase>>,
        foreground_admissions: Arc<AtomicU64>,
    ) -> io::Result<Self> {
        Self::start_inner(
            database,
            foreground_admissions,
            #[cfg(test)]
            None,
        )
    }

    #[cfg(test)]
    fn start_gated(
        database: &Arc<Mutex<AuthorityDatabase>>,
        foreground_admissions: Arc<AtomicU64>,
    ) -> io::Result<Self> {
        Self::start_inner(
            database,
            foreground_admissions,
            Some(Arc::new(ProbeGate::new())),
        )
    }

    #[cfg(test)]
    fn step_probe(&self) -> (Probe, u64) {
        self.probe_gate
            .as_ref()
            .expect("step_probe requires start_gated")
            .step()
    }

    fn start_inner(
        database: &Arc<Mutex<AuthorityDatabase>>,
        foreground_admissions: Arc<AtomicU64>,
        #[cfg(test)] probe_gate: Option<Arc<ProbeGate>>,
    ) -> io::Result<Self> {
        let shared = Arc::new(SharedState {
            contention_started_millis: AtomicU64::new(0),
            base: Instant::now(),
        });
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::new(AtomicBool::new(false));
        let done = Arc::new((Mutex::new(false), Condvar::new()));
        let thread = std::thread::Builder::new()
            .name("tofu-db-auth-watch".to_owned())
            .stack_size(WATCH_STACK_BYTES)
            .spawn({
                let shared = Arc::clone(&shared);
                let stop = Arc::clone(&stop);
                let stopped = Arc::clone(&stopped);
                let done = Arc::clone(&done);
                let database = Arc::clone(database);
                #[cfg(test)]
                let probe_gate = probe_gate.clone();
                move || {
                    let _exit_signal = WatchExitSignal(done);
                    let mut previous_progress = foreground_admissions.load(Ordering::Relaxed);
                    loop {
                        #[cfg(test)]
                        if let Some(gate) = probe_gate.as_ref() {
                            if !gate.wait_for_request(&stop) {
                                break;
                            }
                        }
                        if stop.load(Ordering::Acquire) {
                            break;
                        }
                        let probe = match database.try_lock() {
                            Ok(guard) => {
                                drop(guard);
                                Probe::Free
                            }
                            Err(TryLockError::WouldBlock) => Probe::Busy,
                            Err(TryLockError::Poisoned(_)) => Probe::Poisoned,
                        };
                        let progress = foreground_admissions.load(Ordering::Relaxed);
                        shared.record_probe(
                            shared.elapsed_millis(),
                            probe,
                            progress != previous_progress,
                        );
                        previous_progress = progress;
                        #[cfg(test)]
                        if let Some(gate) = probe_gate.as_ref() {
                            gate.publish(
                                probe,
                                shared.contention_started_millis.load(Ordering::Acquire),
                            );
                            continue;
                        }
                        if stop.load(Ordering::Acquire) {
                            break;
                        }
                        std::thread::park_timeout(WATCH_POLL_INTERVAL);
                    }
                    stopped.store(true, Ordering::Release);
                }
            })?;
        Ok(Self {
            stop,
            done,
            thread: Mutex::new(Some(thread)),
            observer: AuthorityContentionObserver { shared, stopped },
            #[cfg(test)]
            probe_gate,
        })
    }

    pub fn observer(&self) -> AuthorityContentionObserver {
        self.observer.clone()
    }

    pub(crate) fn signal_stop(&self) {
        self.stop.store(true, Ordering::Release);
        #[cfg(test)]
        if let Some(gate) = self.probe_gate.as_ref() {
            gate.close();
        }
        if let Ok(guard) = self.thread.lock() {
            if let Some(thread) = guard.as_ref() {
                thread.thread().unpark();
            }
        }
    }

    pub fn stop_and_join(&self) -> io::Result<()> {
        self.signal_stop();
        let thread = self
            .thread
            .lock()
            .map_err(|_| io::Error::other("authority watch thread lock poisoned"))?
            .take();
        if let Some(thread) = thread {
            thread.thread().unpark();
            let (done, cvar) = &*self.done;
            let guard = done.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (finished, _) = cvar
                .wait_timeout_while(guard, WATCH_STOP_JOIN_BUDGET, |finished| !*finished)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !*finished {
                return Ok(());
            }
            drop(finished);
            thread
                .join()
                .map_err(|_| io::Error::other("authority contention watch panicked"))?;
        }
        self.observer.stopped.store(true, Ordering::Release);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completed_hold_counters_keep_total_and_largest_concurrent_duration() {
        let counters = Arc::new(HoldCounters::new());
        let threads: Vec<_> = (1..=4)
            .map(|nanos| {
                let counters = Arc::clone(&counters);
                std::thread::spawn(move || {
                    for _ in 0..1000 {
                        counters.record(nanos);
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(counters.calls.load(Ordering::Relaxed), 4000);
        assert_eq!(counters.nanos.load(Ordering::Relaxed), 10000);
        assert_eq!(counters.maximum.load(Ordering::Relaxed), 4);
        assert!(background_hold("turn.append_settled").is_none());
        assert!(background_hold("private owner/key/payload").is_none());
        for (hold, name) in BACKGROUND_HOLDS {
            assert_eq!(background_hold(name).unwrap() as u8, hold as u8);
        }
        eprintln!(
            "authority_hold_resources: counters={} timer={} commits={}",
            std::mem::size_of_val(&HOLD_COUNTERS),
            std::mem::size_of::<AuthorityHoldTimer<'_>>(),
            std::mem::size_of::<crate::request_profile::HoldCommits>()
        );
    }

    #[test]
    fn slow_hold_line_names_exclusive_phases_then_stages_in_descending_order() {
        let mut phases = [0; HOLD_PHASE_NAMES.len()];
        phases[HoldPhase::Read as usize] = 1_500_200_000;
        phases[HoldPhase::Journal as usize] = 99_800_000;
        phases[HoldPhase::Other as usize] = 400_000_000;
        phases[HoldPhase::Sync as usize] = 400_000_000;
        let report = crate::request_profile::HoldReport {
            phases,
            stages: vec![("get_unc_ok", 1_400_000_000), ("wal", 99_800_000)],
            invalid_spans: 0,
            commits: Default::default(),
        };
        assert_eq!(hold_message("turn.event.record", Duration::from_millis(2_400), Some(&report)),
            "operation=turn.event.record elapsed_ms=2400 phases=read:1500.2,sync:400.0,other:400.0,\
             journal:99.8 stages=get_unc_ok:1400.0,wal:99.8");
        assert_eq!(
            hold_message("rotation.install", Duration::from_millis(1_250), None),
            "operation=rotation.install elapsed_ms=1250"
        );
        let crossing = crate::request_profile::HoldReport {
            phases: [0; HOLD_PHASE_NAMES.len()],
            stages: Vec::new(),
            invalid_spans: 2,
            commits: Default::default(),
        };
        assert!(hold_message("x", Duration::from_secs(1), Some(&crossing))
            .ends_with(" invalid_spans=2"));
    }

    /// One attributed hold around one real commit, as the dispatch hold wraps a
    /// command's commit; returns the line the hold prints once it is slow.
    fn committed_hold_line(
        database: &mut AuthorityDatabase,
        build: impl FnOnce(&AuthorityDatabase, &mut crate::authority::AuthorityTransaction),
    ) -> String {
        let mut transaction = database.begin(7, 11).unwrap();
        build(database, &mut transaction);
        let token = crate::request_profile::begin_hold().unwrap();
        database.commit(transaction).unwrap();
        let report = crate::request_profile::finish_hold(token, 1_000_000_000, true);
        hold_message("spec", Duration::from_secs(1), Some(&report))
    }

    fn hold_field<'a>(line: &'a str, name: &str) -> Option<&'a str> {
        line.split(' ')
            .find_map(|token| token.strip_prefix(name)?.strip_prefix('='))
    }

    fn hold_stage_names(line: &str) -> Vec<&str> {
        hold_field(line, "stages").map_or_else(Vec::new, |stages| {
            stages
                .split(',')
                .filter_map(|stage| stage.split_once(':').map(|(name, _)| name))
                .collect()
        })
    }

    #[test]
    fn slow_hold_lines_name_the_commit_path_and_what_the_engine_carried_or_spilled() {
        let directory = tempfile::tempdir().unwrap();
        let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
        database.set_write_overlay_for_test(true);
        let key = |index: usize| {
            crate::entity::EntityKey::new(7, 11, "hold_shape", format!("row-{index:06}").as_bytes())
                .unwrap()
        };
        let put_bytes = crate::entity::overlay_write_bytes(key(0).encoded().len(), Some(100));

        let overlay = committed_hold_line(&mut database, |db, tx| {
            for index in 0..3 {
                db.entity_put(tx, key(index), vec![1; 100]).unwrap();
            }
        });
        let delta = (4 + 3 * put_bytes).to_string();
        assert_eq!(hold_field(&overlay, "commit"), Some("overlay"), "{overlay}");
        assert_eq!(hold_field(&overlay, "writes"), Some("3"), "{overlay}");
        assert_eq!(
            hold_field(&overlay, "delta_bytes"),
            Some(delta.as_str()),
            "{overlay}"
        );
        assert_eq!(hold_field(&overlay, "structural"), None, "{overlay}");
        assert_eq!(hold_field(&overlay, "oversized"), None, "{overlay}");
        assert!(hold_field(&overlay, "carried_bytes").is_some(), "{overlay}");
        assert_eq!(hold_field(&overlay, "spilled_blocks"), None, "{overlay}");
        assert!(
            hold_stage_names(&overlay).contains(&"write_admission"),
            "{overlay}"
        );

        // More delta than the whole family inline bound can carry.
        let rows = crate::transaction::MAX_INLINE_BYTES / put_bytes + 1;
        let oversized = committed_hold_line(&mut database, |db, tx| {
            for index in 0..rows {
                db.entity_put(tx, key(index), vec![2; 100]).unwrap();
            }
        });
        let (writes, delta) = (rows.to_string(), (4 + rows * put_bytes).to_string());
        assert_eq!(
            hold_field(&oversized, "commit"),
            Some("tree"),
            "{oversized}"
        );
        assert_eq!(
            hold_field(&oversized, "writes"),
            Some(writes.as_str()),
            "{oversized}"
        );
        assert_eq!(
            hold_field(&oversized, "delta_bytes"),
            Some(delta.as_str()),
            "{oversized}"
        );
        assert_eq!(
            hold_field(&oversized, "oversized"),
            Some("overlay_envelope"),
            "{oversized}"
        );
        assert_eq!(hold_field(&oversized, "structural"), None, "{oversized}");

        let structural = committed_hold_line(&mut database, |db, tx| {
            db.entity_retire_range(tx, &key(0), &key(10)).unwrap();
            db.entity_put(tx, key(rows), vec![3; 100]).unwrap();
        });
        assert_eq!(
            hold_field(&structural, "commit"),
            Some("tree"),
            "{structural}"
        );
        assert_eq!(
            hold_field(&structural, "structural"),
            Some("retired"),
            "{structural}"
        );
        assert_eq!(hold_field(&structural, "writes"), Some("1"), "{structural}");
        assert_eq!(hold_field(&structural, "oversized"), None, "{structural}");

        // Pending blocks past the WAL-carried bound make the commit spill them.
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let blob: Vec<u8> = (0..crate::transaction::MAX_CARRIED_PAYLOAD_BYTES + (256 << 10))
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state as u8
            })
            .collect();
        let spilled = committed_hold_line(&mut database, |db, tx| {
            db.stage_blob(tx, &mut std::io::Cursor::new(&blob), blob.len() as u64)
                .unwrap();
            db.entity_put(tx, key(rows + 1), vec![4; 100]).unwrap();
        });
        let carried: usize = hold_field(&spilled, "carried_bytes")
            .expect(&spilled)
            .parse()
            .unwrap();
        assert!(
            carried > crate::transaction::MAX_CARRIED_PAYLOAD_BYTES,
            "{spilled}"
        );
        assert_eq!(hold_field(&spilled, "commit"), Some("overlay"), "{spilled}");
        assert_eq!(
            hold_field(&spilled, "oversized"),
            Some("carried_payload"),
            "{spilled}"
        );
        let blocks: usize = hold_field(&spilled, "spilled_blocks")
            .expect(&spilled)
            .parse()
            .unwrap();
        assert!(blocks > 0, "{spilled}");
        assert!(
            hold_stage_names(&spilled).contains(&"spill_referenced_blocks"),
            "{spilled}"
        );
    }

    #[test]
    fn reporting_holds_own_their_threads_attribution_and_probes_never_do() {
        let stage = crate::fsync_stats::STAGE_WAL;
        {
            let _probe = AuthorityHoldTimer::probe("maintenance.round");
            assert!(crate::request_profile::enter(stage).is_none());
        }
        {
            let hold = AuthorityHoldTimer::start("turn.event.record");
            assert!(hold.attribution.is_some());
            let span = crate::request_profile::enter(stage);
            assert!(span.is_some());
            crate::request_profile::exit(span, 1);
            let nested = AuthorityHoldTimer::start("overlay.publish");
            assert!(nested.attribution.is_none());
            drop(nested);
            assert!(
                crate::request_profile::enter(stage).is_some(),
                "the outer hold still attributes"
            );
        }
        assert!(crate::request_profile::enter(stage).is_none());
        std::thread::spawn(move || assert!(crate::request_profile::enter(stage).is_none()))
            .join()
            .unwrap();
    }

    #[test]
    fn every_stage_name_has_one_phase_or_inherits() {
        // Phases come from the fixed vocabulary; reads, fsyncs and waits are
        // physical and never inherit their caller's phase.
        let names = crate::fsync_stats::STAGE_NAMES.len();
        for stage in 0..names + 32 {
            if let Some(phase) = hold_phase_of_stage(stage) {
                assert!((phase as usize) < HOLD_PHASE_NAMES.len());
                assert_ne!(
                    phase,
                    HoldPhase::Other,
                    "Other is only the uncovered remainder"
                );
            }
        }
        for stage in [
            crate::request_profile::VFS_SYNC,
            crate::fsync_stats::STAGE_WAL_BARRIER_WAIT,
        ] {
            assert_eq!(hold_phase_of_stage(stage), Some(HoldPhase::Sync));
        }
        assert_eq!(
            hold_phase_of_stage(crate::request_profile::VFS_READ),
            Some(HoldPhase::Read)
        );
        assert_eq!(
            hold_phase_of_stage(crate::fsync_stats::STAGE_RETENTION_PRUNE),
            Some(HoldPhase::Retention)
        );
        assert_eq!(hold_phase_of_stage(crate::request_profile::VFS_WRITE), None);
        assert_eq!(
            hold_phase_of_stage(crate::fsync_stats::STAGE_IR_COMMIT),
            None
        );
        // The engine commit's formerly untimed spans: admission and an inline
        // WAL write are journal work, a spill stages blocks, and the packer
        // lock and the loose-shard join are waits on other threads.
        use crate::fsync_stats::{
            STAGE_BACKGROUND_PACK_WAKE, STAGE_LOOSE_SHARD_JOIN, STAGE_SPILL_REFERENCED_BLOCKS,
            STAGE_WAL_INLINE_WRITE, STAGE_WRITE_ADMISSION,
        };
        for (stage, phase) in [
            (STAGE_WRITE_ADMISSION, HoldPhase::Journal),
            (STAGE_WAL_INLINE_WRITE, HoldPhase::Journal),
            (STAGE_SPILL_REFERENCED_BLOCKS, HoldPhase::Stage),
            (STAGE_BACKGROUND_PACK_WAKE, HoldPhase::Wait),
            (STAGE_LOOSE_SHARD_JOIN, HoldPhase::Wait),
        ] {
            assert_eq!(
                hold_phase_of_stage(stage),
                Some(phase),
                "{}",
                crate::fsync_stats::STAGE_NAMES[stage]
            );
        }
    }

    #[test]
    fn busy_sampling_with_handoffs_never_becomes_a_false_wedge() {
        let shared = SharedState {
            contention_started_millis: AtomicU64::new(0),
            base: Instant::now(),
        };
        // Forty busy probes span the actual production wedge threshold.
        // Progress comes from successful foreground acquisitions, not arrivals.
        for now in (250..=30_000).step_by(250) {
            shared.record_probe(now, Probe::Busy, true);
            assert_eq!(shared.contention_started_millis.load(Ordering::Acquire), 0);
        }
        shared.record_probe(30_250, Probe::Busy, false);
        shared.record_probe(41_000, Probe::Busy, false);
        assert_eq!(
            shared.contention_started_millis.load(Ordering::Acquire),
            30_250
        );
        shared.record_probe(41_250, Probe::Busy, true);
        assert_eq!(shared.contention_started_millis.load(Ordering::Acquire), 0);
        shared.record_probe(42_000, Probe::Poisoned, true);
        shared.record_probe(53_000, Probe::Poisoned, true);
        assert_eq!(
            shared.contention_started_millis.load(Ordering::Acquire),
            42_000
        );
    }

    #[test]
    fn independent_authorities_cannot_mask_each_others_wedge() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let a = AuthorityDatabase::initialize(first.path()).unwrap();
        let b = AuthorityDatabase::initialize(second.path()).unwrap();
        let progress_a = a.foreground_admissions();
        let progress_b = b.foreground_admissions();
        a.note_foreground_admission();
        assert_eq!(progress_a.load(Ordering::Relaxed), 1);
        assert_eq!(progress_b.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn observer_reports_zero_contention_when_free() {
        let shared = Arc::new(SharedState {
            contention_started_millis: AtomicU64::new(0),
            base: Instant::now(),
        });
        assert_eq!(shared.contended_milliseconds(), 0);
    }

    #[test]
    fn contention_window_accumulates_until_cleared() {
        let shared = SharedState {
            contention_started_millis: AtomicU64::new(0),
            base: Instant::now(),
        };
        assert_eq!(shared.contended_milliseconds_at(100), 0);

        // First Busy probe starts the window at its timestamp; subsequent
        // Busy probes without progress preserve the original start.
        shared.record_probe(100, Probe::Busy, false);
        assert_eq!(shared.contended_milliseconds_at(100), 0);
        assert_eq!(shared.contended_milliseconds_at(145), 45);
        shared.record_probe(145, Probe::Busy, false);
        assert_eq!(shared.contended_milliseconds_at(260), 160);

        // Reaching AUTHORITY_WEDGE_THRESHOLD marks the observer wedged.
        let threshold_ms = AUTHORITY_WEDGE_THRESHOLD.as_millis() as u64;
        assert_eq!(
            shared.contended_milliseconds_at(100 + threshold_ms),
            threshold_ms
        );

        // A Free probe clears the accumulated window back to zero.
        shared.record_probe(100 + threshold_ms + 50, Probe::Free, false);
        assert_eq!(shared.contended_milliseconds_at(100 + threshold_ms + 50), 0);

        // Synthetic observer validates the wedge threshold boundary directly.
        let below = AuthorityContentionObserver::for_test(0);
        assert!(!below.wedged());
        let at_wedge = AuthorityContentionObserver::for_test(threshold_ms + 500);
        assert!(at_wedge.wedged());
    }

    #[test]
    fn watch_thread_tracks_a_held_mutex() {
        let directory = tempfile::tempdir().unwrap();
        let database = AuthorityDatabase::initialize(directory.path()).unwrap();
        let progress = database.foreground_admissions();
        let guarded = Arc::new(Mutex::new(database));
        let watch = AuthorityContentionWatch::start_gated(&guarded, Arc::clone(&progress)).unwrap();
        let observer = watch.observer();
        observer.require_healthy().unwrap();

        // 1. Free authority reports zero contention.
        assert_eq!(watch.step_probe(), (Probe::Free, 0));
        assert_eq!(observer.contended_milliseconds(), 0);
        assert!(!observer.wedged());

        // 2. Holding the real authority mutex starts a continuous contention window.
        let held = guarded.lock().unwrap();
        let (probe, started) = watch.step_probe();
        assert_eq!(probe, Probe::Busy);
        assert!(
            started > 0,
            "busy probe without foreground progress must record a contention start"
        );

        // 3. Advancing foreground admissions while held proves handoff and resets contention.
        held.note_foreground_admission();
        assert_eq!(
            watch.step_probe(),
            (Probe::Busy, 0),
            "foreground admission progress must clear contention even if next probe is busy"
        );

        // 4. Holding without further progress restarts contention.
        let (probe, restarted) = watch.step_probe();
        assert_eq!(probe, Probe::Busy);
        assert!(
            restarted > 0,
            "stalled holder without progress must re-open contention window"
        );

        // 5. Releasing the mutex clears contention on the next probe.
        drop(held);
        assert_eq!(watch.step_probe(), (Probe::Free, 0));
        assert_eq!(observer.contended_milliseconds(), 0);

        watch.stop_and_join().unwrap();
        let stopped_err = observer
            .require_healthy()
            .expect_err("stopped watch must report unhealthy");
        assert_eq!(stopped_err.kind(), io::ErrorKind::Other);
        assert!(
            stopped_err.to_string().contains("stopped unexpectedly"),
            "{stopped_err}"
        );
    }
}
