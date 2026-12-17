//! One-shot launch resource observation and bounded daemon budget derivation.
//!
//! The production probe reads CPU affinity/quota, host/cgroup memory and volume
//! headroom once. Missing core observations select a fixed lean profile; no
//! background sampler or unbounded system-file read is created.

use std::fs::File;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::thread;

use crate::generated_storage_v2::{FRAME_MEMORY_HEADROOM_DIVISOR, MAX_CONNECTION_REUSE_TARGET};
use crate::generated_tofudb_ir::SEARCH_PROJECTION_VOLUME_FREE_PERCENT;
use crate::generated_tofudb_ir::{
    MAX_CHECKPOINT_MATERIALIZE_BATCH_BYTES, PAYLOAD_SEGMENT_CACHE_BYTES,
    RESOURCE_GATE_REFERENCE_PEAK_RSS_BYTES, RESOURCE_GATE_REFERENCE_RETAINED_BYTES,
};
pub use crate::generated_tofudb_ir::{MAX_SEARCH_PROJECTION_BYTES, MIN_SEARCH_PROJECTION_BYTES};

const MIB: u64 = 1024 * 1024;
const MAX_SYSTEM_FILE_BYTES: u64 = 16 * 1024;
const LEAN_CONNECTIONS: usize = 4;

// Hot-data residency budgets (evict-only `retention` caches; never limit or
// refuse user work). The probed budgets scale linearly with memory headroom
// between the legacy personal floors and explicit hardware-independent upper
// bounds (32× the floor, matching `overlay_budget_bytes` and
// `resident_projections_max_bytes`, and aligning with the existing
// `RESOURCE_GATE_REFERENCE_RETAINED_BYTES` / `RESOURCE_GATE_REFERENCE_PEAK_RSS_BYTES`
// contract bounds) so a 1 TiB host does not duplicate tens of GiB of file data
// into anonymous heap instead of letting the OS page cache hold multi-GB
// working sets. Explicit `TOFU_DB_BLOCK_CACHE_MIB` / `TOFU_DB_PAGE_CACHE_MIB`
// overrides remain honored up to a quarter of observed headroom.
const MIN_BLOCK_CACHE_BYTES: usize = 32 * MIB as usize;
const MAX_BLOCK_CACHE_BYTES: usize = RESOURCE_GATE_REFERENCE_RETAINED_BYTES as usize;
const MIN_PAGE_CACHE_BYTES: usize = 16 * MIB as usize;
const MAX_PAGE_CACHE_BYTES: usize = RESOURCE_GATE_REFERENCE_PEAK_RSS_BYTES as usize;
// Each explicit override may use at most a quarter of observed headroom.
const HOT_CACHE_OVERRIDE_HEADROOM_DIVISOR: u64 = 4;

// Write-path and segment-index budgets. Same derivation contract as the
// hot-data caches above: the floor is the measured personal default, the
// probed share scales with headroom up to a bounded ceiling, and the
// explicit byte-unit env override wins with its historical clamp.
// * overlay budget: memory-resident pending deltas before a background
//   drain; a memory-headroom commodity, floored at the 2026-09-19 measured
//   8 MiB, ceilinged at the consumer's 256 MiB structural clamp.
// * overlay WAL watermark: structural, not probed — 4/5 of the soft
//   rotation threshold (= the historical 48 MiB) so the backstop always
//   tracks the WAL geometry instead of drifting as a second magic number.
// * checkpoint materialize batch: one fenced step costs ~300 ms per 8 MiB
//   on a network mount (2026-09-22 FUSE storm), so network volumes stay at
//   the 8 MiB floor; other volumes scale to 32 MiB (the packer's own
//   steady-state segment target) with headroom.
// * payload segment index cache: parsed verified indexes, floored at the
//   legacy 64 MiB and probed up to `RESOURCE_GATE_REFERENCE_PEAK_RSS_BYTES`
//   (512 MiB, matching the 32 GiB reference headroom of `overlay_budget_bytes`
//   and `resident_projections_max_bytes`); the explicit override retains the
//   consumer's 16 GiB clamp (including 0 = disabled).
const MIN_OVERLAY_BUDGET_PROBED_BYTES: usize = 8 * MIB as usize;
const MAX_MATERIALIZE_BATCH_PROBED_BYTES: u64 = 32 * MIB;
const MAX_PAYLOAD_SEGMENT_CACHE_PROBED_BYTES: usize =
    RESOURCE_GATE_REFERENCE_PEAK_RSS_BYTES as usize;
const BYTES_PER_CONNECTION: u64 = 16 * MIB;
pub const CONNECTION_STACK_BYTES: usize = 1024 * 1024;
pub use crate::generated_storage_v2::MIN_WRITABLE_VOLUME_FREE_BYTES;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct LaunchResourceSnapshot {
    pub logical_cpus: Option<usize>,
    pub memory_capacity_bytes: Option<u64>,
    pub memory_headroom_bytes: Option<u64>,
    pub volume_free_bytes: Option<u64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DaemonResourceBudget {
    pub maximum_connections: usize,
    pub maximum_frame_bytes: usize,
    pub connection_stack_bytes: usize,
    pub search_projection_maximum_bytes_per_owner: u64,
    pub timer_live_capacity: usize,
    pub block_cache_bytes: usize,
    pub entity_page_cache_bytes: usize,
    pub overlay_budget_bytes: usize,
    pub overlay_wal_watermark_bytes: u64,
    pub checkpoint_materialize_batch_bytes: u64,
    pub payload_segment_cache_bytes: usize,
    pub resident_projections_max_bytes: usize,
    pub snapshot: LaunchResourceSnapshot,
    pub used_lean_fallback: bool,
}

impl DaemonResourceBudget {
    /// Observation-only embedded input memory hint, distinct from owned byte
    /// accounting. Scale with observed headroom; a missing probe retains the
    /// lean raw-frame hint. This reserves no RAM and rejects no requests.
    pub fn embedded_request_memory_bytes(&self) -> usize {
        if self.used_lean_fallback {
            return self.maximum_frame_bytes;
        }
        usize::try_from(
            self.snapshot.memory_headroom_bytes.unwrap_or(0)
                / crate::generated_storage_v2::EMBEDDED_REQUEST_MEMORY_HEADROOM_DIVISOR,
        )
        .unwrap_or(usize::MAX)
        .max(self.maximum_frame_bytes)
    }

    pub fn from_snapshot(snapshot: LaunchResourceSnapshot) -> Self {
        Self::from_snapshot_with_volume_class(snapshot, None)
    }

    /// Full derivation with the authority volume's classification. An
    /// unobserved class (`None`/`Unknown`) derives exactly like `Local`;
    /// only an observed `Network` mount holds the checkpoint materialize
    /// batch at its floor.
    pub fn from_snapshot_with_volume_class(
        snapshot: LaunchResourceSnapshot,
        volume_class: Option<VolumeClass>,
    ) -> Self {
        Self::derive(
            snapshot,
            volume_class,
            &ResourceOverrides::from_launch_environment(),
        )
    }

    /// The snapshot, volume class and explicit overrides fully determine the
    /// budget; only the launch entry above reads the process environment.
    fn derive(
        snapshot: LaunchResourceSnapshot,
        volume_class: Option<VolumeClass>,
        overrides: &ResourceOverrides,
    ) -> Self {
        let Some(logical_cpus) = snapshot.logical_cpus.filter(|value| *value > 0) else {
            return Self::lean(snapshot, overrides);
        };
        if snapshot.memory_capacity_bytes.is_none() || snapshot.volume_free_bytes.is_none() {
            return Self::lean(snapshot, overrides);
        }
        let Some(memory_headroom_bytes) = snapshot.memory_headroom_bytes else {
            return Self::lean(snapshot, overrides);
        };
        let memory_connections = usize::try_from(memory_headroom_bytes / BYTES_PER_CONNECTION)
            .unwrap_or(usize::MAX)
            .max(1);
        // Legacy readiness maximumConnections now sizes initial transport
        // reservations and idle reuse. It never rejects active socket callers.
        // Embedded delivery also observes this reuse target without capping active jobs.
        let maximum_connections = logical_cpus
            .saturating_mul(16)
            .min(memory_connections)
            .clamp(1, MAX_CONNECTION_REUSE_TARGET);
        let maximum_frame_bytes =
            usize::try_from(memory_headroom_bytes / FRAME_MEMORY_HEADROOM_DIVISOR as u64)
                .unwrap_or(usize::MAX);
        Self {
            maximum_connections,
            maximum_frame_bytes,
            connection_stack_bytes: CONNECTION_STACK_BYTES,
            search_projection_maximum_bytes_per_owner: snapshot
                .volume_free_bytes
                .unwrap_or(MIN_SEARCH_PROJECTION_BYTES)
                .saturating_mul(SEARCH_PROJECTION_VOLUME_FREE_PERCENT)
                .saturating_div(100)
                .clamp(MIN_SEARCH_PROJECTION_BYTES, MAX_SEARCH_PROJECTION_BYTES),
            timer_live_capacity: timer_live_capacity(logical_cpus),
            block_cache_bytes: cache_capacity_bytes(
                memory_headroom_bytes / 16,
                MIN_BLOCK_CACHE_BYTES,
                MAX_BLOCK_CACHE_BYTES,
                memory_headroom_bytes,
                overrides.block_cache_mib.as_deref(),
            ),
            entity_page_cache_bytes: cache_capacity_bytes(
                memory_headroom_bytes / 32,
                MIN_PAGE_CACHE_BYTES,
                MAX_PAGE_CACHE_BYTES,
                memory_headroom_bytes,
                overrides.page_cache_mib.as_deref(),
            ),
            overlay_budget_bytes: overlay_budget_bytes(
                memory_headroom_bytes,
                overrides.overlay_budget_bytes.as_deref(),
            ),
            overlay_wal_watermark_bytes: overlay_wal_watermark_bytes(
                overrides.overlay_wal_watermark_bytes.as_deref(),
            ),
            checkpoint_materialize_batch_bytes: checkpoint_materialize_batch_bytes(
                memory_headroom_bytes,
                volume_class,
                overrides.checkpoint_materialize_batch_bytes.as_deref(),
            ),
            payload_segment_cache_bytes: payload_segment_cache_bytes(
                memory_headroom_bytes,
                overrides.payload_segment_cache_bytes.as_deref(),
            ),
            resident_projections_max_bytes: resident_projections_max_bytes(memory_headroom_bytes),
            snapshot,
            used_lean_fallback: false,
        }
    }

    pub fn has_volume_pressure(&self) -> bool {
        self.snapshot
            .volume_free_bytes
            .is_some_and(|bytes| bytes < MIN_WRITABLE_VOLUME_FREE_BYTES)
    }

    fn lean(snapshot: LaunchResourceSnapshot, overrides: &ResourceOverrides) -> Self {
        Self {
            maximum_connections: LEAN_CONNECTIONS,
            maximum_frame_bytes: 16 * MIB as usize,
            connection_stack_bytes: CONNECTION_STACK_BYTES,
            search_projection_maximum_bytes_per_owner: MIN_SEARCH_PROJECTION_BYTES,
            timer_live_capacity: timer_live_capacity(4),
            block_cache_bytes: MIN_BLOCK_CACHE_BYTES,
            entity_page_cache_bytes: MIN_PAGE_CACHE_BYTES,
            overlay_budget_bytes: MIN_OVERLAY_BUDGET_PROBED_BYTES,
            overlay_wal_watermark_bytes: overlay_wal_watermark_bytes(
                overrides.overlay_wal_watermark_bytes.as_deref(),
            ),
            checkpoint_materialize_batch_bytes: MAX_CHECKPOINT_MATERIALIZE_BATCH_BYTES,
            payload_segment_cache_bytes: PAYLOAD_SEGMENT_CACHE_BYTES,
            resident_projections_max_bytes: MIN_RESIDENT_PROJECTIONS_BYTES,
            snapshot,
            used_lean_fallback: true,
        }
    }
}

/// Explicit operator escape hatches, read from the launch environment once per
/// derivation. Each keeps its consumer's historical parse and clamp below.
#[derive(Default)]
struct ResourceOverrides {
    block_cache_mib: Option<String>,
    page_cache_mib: Option<String>,
    overlay_budget_bytes: Option<String>,
    overlay_wal_watermark_bytes: Option<String>,
    checkpoint_materialize_batch_bytes: Option<String>,
    payload_segment_cache_bytes: Option<String>,
}

impl ResourceOverrides {
    fn from_launch_environment() -> Self {
        let read = |name: &str| std::env::var(name).ok();
        Self {
            block_cache_mib: read("TOFU_DB_BLOCK_CACHE_MIB"),
            page_cache_mib: read("TOFU_DB_PAGE_CACHE_MIB"),
            overlay_budget_bytes: read("TOFU_DB_OVERLAY_BUDGET_BYTES"),
            overlay_wal_watermark_bytes: read("TOFU_DB_OVERLAY_WAL_WATERMARK_BYTES"),
            checkpoint_materialize_batch_bytes: read("TOFU_DB_CHECKPOINT_MATERIALIZE_BATCH_BYTES"),
            payload_segment_cache_bytes: read("TOFU_DB_PAYLOAD_SEGMENT_CACHE_BYTES"),
        }
    }
}

/// Resolve one hot-data cache budget: the probed share clamped between the
/// legacy floor and the explicit hardware-independent retention ceiling, with
/// an explicit MiB override winning over the probe up to `headroom / 4`.
fn cache_capacity_bytes(
    probed_share: u64,
    floor: usize,
    probed_ceiling: usize,
    memory_headroom_bytes: u64,
    override_mib: Option<&str>,
) -> usize {
    let override_ceiling =
        usize::try_from(memory_headroom_bytes / HOT_CACHE_OVERRIDE_HEADROOM_DIVISOR)
            .unwrap_or(usize::MAX)
            .max(floor);
    let effective_probed_ceiling = probed_ceiling.min(override_ceiling).max(floor);
    let probed = usize::try_from(probed_share)
        .unwrap_or(effective_probed_ceiling)
        .clamp(floor, effective_probed_ceiling);
    override_mib
        .and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|value| *value > 0)
        .map(|mib| mib.saturating_mul(MIB as usize).min(override_ceiling))
        .unwrap_or(probed)
}

/// Overlay merge byte budget: headroom/128 between the measured 8 MiB floor
/// and the consumer's 256 MiB structural clamp; the explicit byte-unit
/// override keeps the consumer's historical 1..256 MiB clamp.
fn overlay_budget_bytes(memory_headroom_bytes: u64, override_bytes: Option<&str>) -> usize {
    let probed = usize::try_from(memory_headroom_bytes / 128)
        .unwrap_or(usize::MAX)
        .clamp(
            MIN_OVERLAY_BUDGET_PROBED_BYTES,
            crate::entity::OVERLAY_BUDGET_BYTES_MAX,
        );
    override_bytes
        .and_then(|value| value.parse::<usize>().ok())
        .map(|value| {
            value.clamp(
                crate::entity::OVERLAY_BUDGET_BYTES_MIN,
                crate::entity::OVERLAY_BUDGET_BYTES_MAX,
            )
        })
        .unwrap_or(probed)
}

/// Overlay WAL watermark: 4/5 of the soft rotation threshold (exactly the
/// historical 48 MiB default), so the backstop derives from the WAL geometry
/// by construction. The explicit override keeps the consumer's clamp, which
/// preserves ≥4 MiB of headroom under the 64 MiB active-WAL hard ceiling.
fn overlay_wal_watermark_bytes(override_bytes: Option<&str>) -> u64 {
    let probed = crate::ACTIVE_LOG_ROTATE_BYTES * 4 / 5;
    override_bytes
        .and_then(|value| value.parse::<u64>().ok())
        .map(|value| {
            value.clamp(
                crate::entity::OVERLAY_WAL_WATERMARK_BYTES_MIN,
                crate::entity::OVERLAY_WAL_WATERMARK_BYTES_MAX,
            )
        })
        .unwrap_or(probed)
}

/// Per-step checkpoint materialization budget: network volumes stay at the
/// 8 MiB generated floor (one fenced step costs ~300 ms per 8 MiB there);
/// other volumes scale with headroom/256 up to 32 MiB, the packer's own
/// steady-state segment target. The explicit override keeps the consumer's
/// half-segment ceiling.
fn checkpoint_materialize_batch_bytes(
    memory_headroom_bytes: u64,
    volume_class: Option<VolumeClass>,
    override_bytes: Option<&str>,
) -> u64 {
    let probed = match volume_class {
        Some(VolumeClass::Network) => MAX_CHECKPOINT_MATERIALIZE_BATCH_BYTES,
        _ => (memory_headroom_bytes / 256).clamp(
            MAX_CHECKPOINT_MATERIALIZE_BATCH_BYTES,
            MAX_MATERIALIZE_BATCH_PROBED_BYTES,
        ),
    };
    const CEILING: u64 = crate::payload_segment::MAX_SEGMENT_PAYLOAD_BYTES / 2;
    override_bytes
        .and_then(|raw| raw.parse::<u64>().ok())
        .filter(|value| *value > 0)
        .map(|value| value.min(CEILING))
        .unwrap_or(probed)
}

/// Verified open-segment index cache: headroom/64 between the legacy 64 MiB
/// floor and the 512 MiB hardware-independent retention ceiling; the explicit
/// override keeps the consumer's exact semantics (0 = disabled, up to 16 GiB).
fn payload_segment_cache_bytes(memory_headroom_bytes: u64, override_bytes: Option<&str>) -> usize {
    let probed_ceiling = MAX_PAYLOAD_SEGMENT_CACHE_PROBED_BYTES
        .min(crate::payload_segment::MAX_SEGMENT_CACHE_BUDGET_BYTES);
    let probed = usize::try_from(memory_headroom_bytes / 64)
        .unwrap_or(probed_ceiling)
        .clamp(PAYLOAD_SEGMENT_CACHE_BYTES, probed_ceiling);
    crate::payload_segment::segment_cache_budget_override(override_bytes).unwrap_or(probed)
}

const MIN_RESIDENT_PROJECTIONS_BYTES: usize = 8 * MIB as usize;
const MAX_RESIDENT_PROJECTIONS_BYTES: usize = 256 * MIB as usize;

/// Byte-bounded evict-only ceiling for `ResidentProjections`: headroom/128
/// clamped strictly to 8..=256 MiB (64 MiB on 8 GiB headroom) so resident
/// turn projections never scale unboundedly on large hosts.
fn resident_projections_max_bytes(memory_headroom_bytes: u64) -> usize {
    usize::try_from(memory_headroom_bytes / 128)
        .unwrap_or(MAX_RESIDENT_PROJECTIONS_BYTES)
        .clamp(
            MIN_RESIDENT_PROJECTIONS_BYTES,
            MAX_RESIDENT_PROJECTIONS_BYTES,
        )
}

fn timer_live_capacity(_logical_cpus: usize) -> usize {
    // Retired compatibility metric; no watcher count admission quota.
    0
}

pub fn probe_launch_resources(volume_path: &Path) -> LaunchResourceSnapshot {
    let affinity_cpus = thread::available_parallelism()
        .ok()
        .map(|value| value.get());
    let cgroup_cpus = cgroup_cpu_limit();
    let logical_cpus = minimum_present(affinity_cpus, cgroup_cpus);
    let host_memory = host_memory_observation();
    let cgroup_memory = cgroup_memory_observation();
    let memory_capacity_bytes = minimum_present(
        host_memory.map(|value| value.0),
        cgroup_memory.map(|value| value.0),
    );
    let memory_headroom_bytes = minimum_present(
        host_memory.map(|value| value.1),
        cgroup_memory.map(|value| value.0.saturating_sub(value.1)),
    );
    let volume_free_bytes = fs2::available_space(volume_path).ok();
    LaunchResourceSnapshot {
        logical_cpus,
        memory_capacity_bytes,
        memory_headroom_bytes,
        volume_free_bytes,
    }
}

/// Coarse durability-relevant classification of one volume. Network/fuse
/// mounts pay per-fsync latency orders of magnitude above local block
/// devices (the 2026-09-18 FUSE-storm postmortem), so the automatic WAL
/// durability policy tiers on this observation; explicit `--durability`
/// always wins over it.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum VolumeClass {
    Local,
    Network,
    #[default]
    Unknown,
}

/// Classifies the volume hosting `path`. Any observation gap — a missing
/// mount table, an unparseable entry, a non-Linux platform — reports
/// `Unknown`, and the durability policy treats `Unknown` exactly like
/// `Local` (the always-safe tier).
pub fn volume_class(path: &Path) -> VolumeClass {
    platform_volume_class(path)
}

const MAX_MOUNTS_BYTES: u64 = 64 * 1024;

#[cfg(target_os = "linux")]
fn platform_volume_class(path: &Path) -> VolumeClass {
    let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mut bytes = Vec::new();
    let Ok(file) = File::open("/proc/mounts") else {
        return VolumeClass::Unknown;
    };
    if file
        .take(MAX_MOUNTS_BYTES + 1)
        .read_to_end(&mut bytes)
        .is_err()
        || bytes.len() as u64 > MAX_MOUNTS_BYTES
    {
        return VolumeClass::Unknown;
    }
    let Ok(document) = String::from_utf8(bytes) else {
        return VolumeClass::Unknown;
    };
    classify_mounts(&document, &canonical)
}

/// Longest-mount-prefix classification over one `/proc/mounts` document;
/// pure so every edge case is a deterministic unit fixture.
#[cfg(target_os = "linux")]
fn classify_mounts(document: &str, canonical: &Path) -> VolumeClass {
    let mut best: Option<(usize, &str)> = None;
    for line in document.lines() {
        let mut fields = line.split_ascii_whitespace();
        let (Some(_source), Some(target), Some(fstype)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let mount = Path::new(target);
        if canonical.starts_with(mount) && best.is_none_or(|(length, _)| target.len() > length) {
            best = Some((target.len(), fstype));
        }
    }
    match best {
        Some((_, fstype)) if is_network_fstype(fstype) => VolumeClass::Network,
        Some(_) => VolumeClass::Local,
        None => VolumeClass::Unknown,
    }
}

/// The automatic launch-time WAL durability tier for one authority path
/// when no explicit `--durability` was given.
pub fn automatic_wal_durability(path: &Path) -> crate::wal::WalDurability {
    match volume_class(path) {
        VolumeClass::Network => crate::wal::WalDurability::Normal,
        _ => crate::wal::WalDurability::Strict,
    }
}

#[cfg(target_os = "linux")]
fn is_network_fstype(fstype: &str) -> bool {
    fstype.starts_with("fuse")
        || matches!(
            fstype,
            "nfs" | "nfs4" | "cifs" | "smbfs" | "smb3" | "ceph" | "glusterfs" | "9p" | "sshfs"
        )
}

#[cfg(not(target_os = "linux"))]
fn platform_volume_class(_path: &Path) -> VolumeClass {
    VolumeClass::Unknown
}

fn minimum_present<T: Ord + Copy>(first: Option<T>, second: Option<T>) -> Option<T> {
    match (first, second) {
        (Some(first), Some(second)) => Some(first.min(second)),
        (Some(value), None) | (None, Some(value)) => Some(value),
        (None, None) => None,
    }
}

/// Returns `(capacity_bytes, headroom_bytes)` for host memory, or `None`
/// when the platform offers no bounded observation. Linux reads
/// `/proc/meminfo`; macOS uses `sysctl`; Windows uses
/// `GlobalMemoryStatusEx`. A missing observation selects the lean profile.
#[cfg(target_os = "linux")]
fn host_memory_observation() -> Option<(u64, u64)> {
    let document = read_bounded(Path::new("/proc/meminfo")).ok()?;
    let total = meminfo_bytes(&document, "MemTotal:")?;
    let available = meminfo_bytes(&document, "MemAvailable:")?;
    Some((total, available.min(total)))
}

/// macOS host memory: capacity from `sysctl hw.memsize`, headroom from the
/// Mach `host_statistics64` free+inactive page counts. There is no reliable
/// sysctl node for available memory, so the Mach host port is queried
/// directly; the page size comes from `vm_page_size`.
#[cfg(target_os = "macos")]
fn host_memory_observation() -> Option<(u64, u64)> {
    const HOST_VM_INFO64: i32 = 4; // HOST_VM_INFO flavor selecting vm_statistics64
    const HOST_VM_INFO64_COUNT: u32 = 38; // sizeof(vm_statistics64_data_t)/sizeof(integer_t)
    #[repr(C)]
    struct VmStatistics64 {
        free_count: u32,
        active_count: u32,
        inactive_count: u32,
        wire_count: u32,
        zero_fill_count: u64,
        reactivations: u64,
        pageins: u64,
        pageouts: u64,
        faults: u64,
        cow_faults: u64,
        lookups: u64,
        hits: u64,
        purges: u64,
        purgeable_count: u32,
        speculative_count: u32,
        decompressions: u64,
        compressions: u64,
        swapins: u64,
        swapouts: u64,
        compressor_page_count: u32,
        throttled_count: u32,
        external_page_count: u32,
        internal_page_count: u32,
        total_uncompressed_pages_in_compressor: u64,
    }
    type MachPort = u32;
    type KernReturn = i32;
    extern "C" {
        fn mach_host_self() -> MachPort;
        fn host_statistics64(
            host: MachPort,
            flavor: i32,
            info: *mut VmStatistics64,
            count: *mut u32,
        ) -> KernReturn;
        fn vm_page_size() -> u32;
    }
    let capacity = sysctl_scalar("hw.memsize")?;
    let mut stats = std::mem::MaybeUninit::<VmStatistics64>::uninit();
    let mut count = HOST_VM_INFO64_COUNT;
    // SAFETY: `stats` is a valid out-buffer of the declared count.
    let result = unsafe {
        host_statistics64(
            mach_host_self(),
            HOST_VM_INFO64,
            stats.as_mut_ptr(),
            &mut count,
        )
    };
    if result != 0 {
        return Some((capacity, 0));
    }
    let stats = unsafe { stats.assume_init() };
    let page_size = unsafe { vm_page_size() } as u64;
    let headroom = (stats.free_count as u64)
        .saturating_add(stats.inactive_count as u64)
        .saturating_mul(page_size)
        .min(capacity);
    Some((capacity, headroom))
}

/// Spawns `command` with null stdin/stderr and reads at most `max_bytes` from
/// stdout before waiting on exit status. Kills and reaps the child immediately
/// on read error or overflow so stdout is never buffered unboundedly.
#[cfg(any(target_os = "macos", all(test, unix)))]
fn read_bounded_child_output(
    command: &mut std::process::Command,
    max_bytes: u64,
) -> Option<Vec<u8>> {
    let mut child = command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    };
    let mut bytes = Vec::new();
    let read_result = stdout
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes);
    if read_result.is_err() || bytes.len() as u64 > max_bytes {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    }
    let status = child.wait().ok()?;
    if !status.success() {
        return None;
    }
    Some(bytes)
}

/// Runs `sysctl -n <name>` and parses a single bounded unsigned scalar.
#[cfg(target_os = "macos")]
fn sysctl_scalar(name: &str) -> Option<u64> {
    let mut command = std::process::Command::new("/usr/sbin/sysctl");
    command.arg("-n").arg(name);
    let stdout = read_bounded_child_output(&mut command, MAX_SYSTEM_FILE_BYTES)?;
    std::str::from_utf8(&stdout).ok()?.trim().parse().ok()
}

/// Windows host memory via `GlobalMemoryStatusEx`. The struct is
/// stack-allocated and bounded; the call is the canonical Win32 surface.
#[cfg(target_os = "windows")]
fn host_memory_observation() -> Option<(u64, u64)> {
    #[repr(C)]
    struct MemoryStatusEx {
        length: u32,
        memory_load: u32,
        total_phys: u64,
        avail_phys: u64,
        total_page_file: u64,
        avail_page_file: u64,
        total_virtual: u64,
        avail_virtual: u64,
        avail_extended_virtual: u64,
    }
    extern "system" {
        fn GlobalMemoryStatusEx(buffer: *mut MemoryStatusEx) -> i32;
    }
    let mut status = MemoryStatusEx {
        length: std::mem::size_of::<MemoryStatusEx>() as u32,
        memory_load: 0,
        total_phys: 0,
        avail_phys: 0,
        total_page_file: 0,
        avail_page_file: 0,
        total_virtual: 0,
        avail_virtual: 0,
        avail_extended_virtual: 0,
    };
    // SAFETY: `status` is a valid out-buffer of the declared size.
    let ok = unsafe { GlobalMemoryStatusEx(&mut status) };
    if ok == 0 {
        return None;
    }
    Some((status.total_phys, status.avail_phys.min(status.total_phys)))
}

/// Other platforms expose no bounded host-memory observation; the launch
/// budget falls back lean.
#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
fn host_memory_observation() -> Option<(u64, u64)> {
    None
}

#[cfg(target_os = "linux")]
fn meminfo_bytes(document: &str, field: &str) -> Option<u64> {
    let line = document.lines().find(|line| line.starts_with(field))?;
    let kibibytes = line[field.len()..]
        .trim()
        .strip_suffix(" kB")?
        .trim()
        .parse::<u64>()
        .ok()?;
    kibibytes.checked_mul(1024)
}

/// Control-group CPU quotas are a Linux container surface. Other platforms
/// have no equivalent launch-time quota, so they report no observation and
/// rely on the host probe plus the lean fallback.
#[cfg(target_os = "linux")]
fn cgroup_cpu_limit() -> Option<usize> {
    cgroup_v2_cpu_limit().or_else(cgroup_v1_cpu_limit)
}

#[cfg(not(target_os = "linux"))]
fn cgroup_cpu_limit() -> Option<usize> {
    None
}

#[cfg(target_os = "linux")]
fn cgroup_v2_cpu_limit() -> Option<usize> {
    let document = read_bounded(&unified_cgroup_directory()?.join("cpu.max")).ok()?;
    parse_cpu_quota(&document)
}

#[cfg(target_os = "linux")]
fn parse_cpu_quota(document: &str) -> Option<usize> {
    let mut fields = document.split_ascii_whitespace();
    let quota = fields.next()?;
    let period = fields.next()?.parse::<u64>().ok()?;
    if quota == "max" || period == 0 || fields.next().is_some() {
        return None;
    }
    let quota = quota.parse::<u64>().ok()?;
    usize::try_from(quota.saturating_add(period - 1) / period)
        .ok()
        .filter(|value| *value > 0)
}

#[cfg(target_os = "linux")]
fn cgroup_v1_cpu_limit() -> Option<usize> {
    let directory = legacy_cgroup_directory("cpu")?;
    let quota = read_bounded(&directory.join("cpu.cfs_quota_us"))
        .ok()?
        .trim()
        .parse::<i64>()
        .ok()?;
    let period = read_scalar(&directory.join("cpu.cfs_period_us"))?;
    if quota <= 0 || period == 0 {
        return None;
    }
    usize::try_from((quota as u64).saturating_add(period - 1) / period)
        .ok()
        .filter(|value| *value > 0)
}

/// Control-group memory ceilings are Linux-only; see `cgroup_cpu_limit`.
#[cfg(target_os = "linux")]
fn cgroup_memory_observation() -> Option<(u64, u64)> {
    cgroup_v2_memory_observation().or_else(cgroup_v1_memory_observation)
}

#[cfg(not(target_os = "linux"))]
fn cgroup_memory_observation() -> Option<(u64, u64)> {
    None
}

#[cfg(target_os = "linux")]
fn cgroup_v2_memory_observation() -> Option<(u64, u64)> {
    let directory = unified_cgroup_directory()?;
    let maximum = read_scalar(&directory.join("memory.max"))?;
    let current = read_scalar(&directory.join("memory.current"))?;
    Some((maximum, current.min(maximum)))
}

#[cfg(target_os = "linux")]
fn cgroup_v1_memory_observation() -> Option<(u64, u64)> {
    let directory = legacy_cgroup_directory("memory")?;
    let maximum = read_scalar(&directory.join("memory.limit_in_bytes"))?;
    let current = read_scalar(&directory.join("memory.usage_in_bytes"))?;
    Some((maximum, current.min(maximum)))
}

#[cfg(target_os = "linux")]
fn unified_cgroup_directory() -> Option<PathBuf> {
    let membership = read_bounded(Path::new("/proc/self/cgroup")).ok()?;
    let relative = membership.lines().find_map(|line| {
        let mut fields = line.splitn(3, ':');
        if fields.next()? == "0" && fields.next()?.is_empty() {
            sanitize_cgroup_path(fields.next()?)
        } else {
            None
        }
    })?;
    Some(Path::new("/sys/fs/cgroup").join(relative))
}

#[cfg(target_os = "linux")]
fn legacy_cgroup_directory(controller: &str) -> Option<PathBuf> {
    let membership = read_bounded(Path::new("/proc/self/cgroup")).ok()?;
    let relative = membership.lines().find_map(|line| {
        let mut fields = line.splitn(3, ':');
        fields.next()?;
        let controllers = fields.next()?;
        if controllers
            .split(',')
            .any(|candidate| candidate == controller)
        {
            sanitize_cgroup_path(fields.next()?)
        } else {
            None
        }
    })?;
    Some(Path::new("/sys/fs/cgroup").join(controller).join(relative))
}

#[cfg(target_os = "linux")]
fn sanitize_cgroup_path(raw: &str) -> Option<PathBuf> {
    let mut result = PathBuf::new();
    for component in Path::new(raw).components() {
        match component {
            Component::RootDir => {}
            Component::Normal(value) => result.push(value),
            _ => return None,
        }
    }
    Some(result)
}

#[cfg(target_os = "linux")]
fn read_scalar(path: &Path) -> Option<u64> {
    let value = read_bounded(path).ok()?;
    let value = value.trim();
    if value == "max" {
        None
    } else {
        value.parse().ok()
    }
}

fn read_bounded(path: &Path) -> io::Result<String> {
    let mut bytes = Vec::new();
    File::open(path)?
        .take(MAX_SYSTEM_FILE_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_SYSTEM_FILE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "system resource file exceeded its bound",
        ));
    }
    String::from_utf8(bytes)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid system resource file"))
}

#[cfg(test)]
#[path = "resource_probe_tests.rs"]
mod tests;

#[cfg(all(test, unix))]
mod bounded_child_output_tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn bounded_child_output_accepts_exact_limit_and_rejects_overflow() {
        let exact_len = MAX_SYSTEM_FILE_BYTES.to_string();
        let mut exact_cmd = Command::new("head");
        exact_cmd.args(["-c", &exact_len, "/dev/zero"]);
        let exact = read_bounded_child_output(&mut exact_cmd, MAX_SYSTEM_FILE_BYTES);
        assert_eq!(
            exact.as_ref().map(Vec::len),
            Some(MAX_SYSTEM_FILE_BYTES as usize)
        );

        let over_len = (MAX_SYSTEM_FILE_BYTES + 1).to_string();
        let mut over_cmd = Command::new("head");
        over_cmd.args(["-c", &over_len, "/dev/zero"]);
        assert_eq!(
            read_bounded_child_output(&mut over_cmd, MAX_SYSTEM_FILE_BYTES),
            None
        );

        // Unbounded producer terminates promptly via kill + wait without OOM.
        let mut infinite_cmd = Command::new("cat");
        infinite_cmd.arg("/dev/zero");
        assert_eq!(
            read_bounded_child_output(&mut infinite_cmd, MAX_SYSTEM_FILE_BYTES),
            None
        );
    }

    #[test]
    fn bounded_child_output_discards_stderr_and_rejects_nonzero_exit() {
        let mut ok_cmd = Command::new("sh");
        ok_cmd.args(["-c", "printf 42; printf noise >&2"]);
        assert_eq!(
            read_bounded_child_output(&mut ok_cmd, MAX_SYSTEM_FILE_BYTES),
            Some(b"42".to_vec())
        );

        let mut fail_cmd = Command::new("sh");
        fail_cmd.args(["-c", "printf 42; exit 1"]);
        assert_eq!(
            read_bounded_child_output(&mut fail_cmd, MAX_SYSTEM_FILE_BYTES),
            None
        );
    }
}
