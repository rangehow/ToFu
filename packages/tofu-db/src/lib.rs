//! Native TofuDB storage authority.
//!
//! The engine owns semantic operations, WAL recovery, B+Tree entities, turn and
//! search projections, online GC/backup, verification and exclusive process
//! ownership. `docs/STORAGE_TOFUDB.md` owns backend selection and certification;
//! `tofu-manager` supervises the daemon and `tofu-server` reaches it through
//! `tofu-storage-client`.

// The embedded allocator is an explicit build choice; rlib consumers may
// continue defining their own allocator when this feature is disabled.
#[cfg(all(feature = "embedded-mimalloc", not(feature = "allocator-diagnostics")))]
#[global_allocator]
static EMBEDDED_ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;
#[cfg(feature = "allocator-diagnostics")]
mod allocator_diagnostics;
#[cfg(feature = "allocator-diagnostics")]
#[global_allocator]
static EMBEDDED_ALLOCATOR: allocator_diagnostics::AccountingMiMalloc =
    allocator_diagnostics::AccountingMiMalloc::new();

/// Monotonic counter incremented by [`reclaim_allocator_memory`] after major
/// bulk drops so pooled worker threads (`tofu-db-v2-dispatch`,
/// `tofu-db-online-gc`, `tofu-db-background-pack`) run `mi_collect(true)` on
/// their own thread-local mimalloc heap the next time they park.
static ALLOCATOR_RECLAIM_GENERATION: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

thread_local! {
    static LAST_THREAD_RECLAIM_GENERATION: std::cell::Cell<u64> =
        const { std::cell::Cell::new(0) };
}

/// Collects and (when `force` is `true`) purges freed pages from the **calling
/// thread's** default mimalloc heap. Unlike glibc's `malloc_trim`, mimalloc's
/// `mi_collect` operates strictly on the invoking thread's heap, never other
/// threads' heaps. Safe no-op when the thread's heap is not initialized.
pub(crate) fn reclaim_thread_allocator_memory(force: bool) {
    // Reference `mimalloc::MiMalloc` so `libmimalloc-sys` stays linked even in
    // default rlib builds without `embedded-mimalloc`.
    let _keep_linked = std::hint::black_box(mimalloc::MiMalloc);
    extern "C" {
        fn mi_collect(force: bool);
    }
    // SAFETY: `mi_collect` is exported by `libmimalloc-sys`, checks thread-heap
    // initialization internally, and safely collects/purges the calling thread's
    // freed segments without affecting live allocations.
    unsafe {
        mi_collect(force);
    }
    if force {
        let generation = ALLOCATOR_RECLAIM_GENERATION.load(std::sync::atomic::Ordering::Acquire);
        let _ = LAST_THREAD_RECLAIM_GENERATION.try_with(|last| last.set(generation));
    }
}

/// Invoked by long-lived worker threads immediately before parking after work:
/// performs a forced `mi_collect(true)` if a process-wide bulk drop occurred
/// since this thread last collected, or a lightweight `mi_collect(false)`
/// otherwise. Must be called without holding pool or authority locks.
pub(crate) fn reclaim_thread_allocator_on_park() {
    let generation = ALLOCATOR_RECLAIM_GENERATION.load(std::sync::atomic::Ordering::Acquire);
    let force = LAST_THREAD_RECLAIM_GENERATION
        .try_with(|last| {
            if last.get() != generation {
                last.set(generation);
                true
            } else {
                false
            }
        })
        .unwrap_or(false);
    reclaim_thread_allocator_memory(force);
}

/// Returns freed heap pages back to the OS after major bulk drops (GC epoch
/// completion, catalog location table replacement). Calls `mi_collect(true)` on
/// the **calling thread's** mimalloc heap, advances the reclaim generation so
/// pooled worker threads run `mi_collect(true)` on their own heaps when they
/// next park, and on Linux GNU targets calls glibc `malloc_trim(0)` for
/// C-allocated buffers (e.g. zstd contexts). Safe no-op when the thread's
/// mimalloc heap has not been initialized.
pub(crate) fn reclaim_allocator_memory() {
    ALLOCATOR_RECLAIM_GENERATION.fetch_add(1, std::sync::atomic::Ordering::Release);
    reclaim_thread_allocator_memory(true);
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        extern "C" {
            fn malloc_trim(pad: libc::size_t) -> libc::c_int;
        }
        // SAFETY: `malloc_trim(0)` is a thread-safe glibc entry point that
        // releases free heap pages to the OS without affecting live allocations.
        unsafe {
            let _ = malloc_trim(0);
        }
    }
}

#[cfg(test)]
pub(crate) fn allocator_reclaim_generation_for_test() -> u64 {
    ALLOCATOR_RECLAIM_GENERATION.load(std::sync::atomic::Ordering::Acquire)
}

mod artifact;
pub mod at_rest;
pub mod authority;
pub mod authority_gc;
pub mod authority_gc_online;
pub mod authority_watch;
mod online_backup;
pub mod verify;

mod automation_approval;
mod automation_definition;
mod automation_events;
mod automation_presentation;
mod automation_project;
mod automation_responsibility;
mod automation_run;
mod automation_skill_source;
pub mod background_pack;
pub mod backup;
mod backup_copy;
mod backup_gc;
mod billing;
pub mod blob;
mod blob_codec;
pub mod block;
mod browser_site_observation;
mod canonical_json_bytes;
#[cfg(test)]
mod capacity_replay_tests;
pub mod certification;
pub mod certification_matrix;
#[cfg(test)]
mod cold_read_tests;
mod compaction_archive;
pub mod control;
pub mod control_ops;
mod conversation_header;
pub use tofu_contracts::coordinator_board as coordinator_board_contract;
pub use tofu_contracts::paper_build_viewer;
mod coordinator_board;
mod coordinator_deadline;
pub use tofu_contracts::coordinator_deadline as coordinator_deadline_contract;
mod coordinator_report_publication;
mod credential;
pub mod daemon;
mod desktop_pairing;
mod desktop_wait_registration;
#[path = "router_report_notice.rs"]
mod router_report_delivery;
pub use tofu_contracts::automation_flow;
pub use tofu_contracts::conversation_dispatch::OWNER_SCOPED_SETTLED_EDIT_CAPABILITY;
pub use tofu_contracts::conversation_task_read;
pub use tofu_contracts::coordinator_report;
pub use tofu_contracts::desktop_device_waits;
pub use tofu_contracts::desktop_pairing as desktop_pairing_contract;
pub use tofu_contracts::live_guidance;
pub use tofu_contracts::password_session;
pub use tofu_contracts::pending_guidance;
pub use tofu_contracts::project_dispatch::RESPONSIBILITIES_NAMESPACE;
pub use tofu_contracts::research_protocol_draft;
pub use tofu_contracts::router_report_notice;
pub use tofu_contracts::scheduled_compaction;
pub use tofu_contracts::swarm_native_dispatch;
pub use tofu_contracts::trading_market_coverage as trading_market_coverage_contract;
pub use tofu_contracts::trading_replay_read;
pub use tofu_contracts::ui_language;
pub use tofu_contracts::{acceptance_records, account_patch, account_read};
pub use tofu_contracts::{headless_client_sqlite, headless_completion_sqlite};
pub use tofu_contracts::{tool_archive_records, working_facts_records};
mod daily_cost;
pub mod engine;
pub mod engine_log;
pub mod entity;
pub mod entity_branch;
pub(crate) mod entity_overlay;
#[cfg(test)]
mod entity_overlay_tests;
pub mod fastpath;
mod frozen_transcript;
#[doc(hidden)]
pub mod fsync_stats;
mod generated_conversation_change_page;
mod generated_conversation_search;
mod generated_model_context_projection;
mod generated_paper_build;
mod generated_project_dispatch_storage;
mod generated_request_inspector_projection;
pub mod hybrid_index;
pub mod wal_shipper;
pub use tofu_contracts::generated_storage_operations;
pub use tofu_contracts::generated_storage_v2;
mod generated_system_note_vocabulary;
mod generated_task_event_delivery;
pub mod generated_tofudb_ir;
mod generated_unicode_casefold;
mod generated_unicode_simple_fold;
pub mod history;
mod history_payload;
#[cfg(test)]
mod hot_cache_scaling_tests;
mod indexed_stream;
mod integration_workspace;
mod invocation;
mod knowledge;
mod legacy_receipt;
pub mod listener;
mod log_aggregate;
pub mod logical_outbox;
pub mod maintenance;
pub mod migration;
mod model_continuation;
mod model_routing;
mod orchestration;
pub mod outbox_multi_sink;
pub mod outbox_publisher;
pub mod outbox_relay;
pub mod outbox_sink;
pub mod outbox_worker;
mod paper;
mod paper_artifact;
mod paper_build_artifact;
mod paper_build_receipt;
mod paper_document;
mod paper_library;
mod paper_podcast;
mod payload_hints;
pub mod payload_manifest;
mod payload_routing;
pub mod payload_segment;
mod plugin;
mod plugin_rows;
mod portable_import;
pub mod prefetch;
mod project_brain;
mod recovery_witness;
pub use tofu_contracts::storage_protocol as protocol;
pub use tofu_contracts::swarm_result_watch;
mod project_dispatch_cutover;
mod provider;
mod queue;
mod rate_limit;
mod raw_archive;
pub mod receipt;
mod receipt_retention;
mod recent_project;
mod recovery_profile;
pub mod release_signature;
mod request_inspector_projection;
mod request_profile;
mod research;
mod resource_exhaustion;
pub mod resource_gate;
pub mod resource_probe;
mod response_json;
mod rotation_barrier;
mod scheduler;
mod search_dirty;
mod search_text;
mod search_volume;
pub mod semantic;
pub mod semantic_executor;
pub mod sequencer;
pub mod server;
mod store_format;
pub mod stream;
mod swarm;
mod task_result;
mod tenant_user;
mod timer;
pub mod transaction;
pub mod transaction_ir;
mod transcript_archive;
mod turn;
mod turn_projection_patch;
mod turn_projection_segments;
pub mod turn_search_projection;
mod turn_search_runtime;
pub mod turn_search_worker;
mod versioned_document;
pub mod vfs;
pub mod wal;
mod wal_retirement;
mod worker_job;
mod worker_lease_clock;
#[cfg(test)]
mod write_amplification_tests;

pub const FORMAT_VERSION: u32 = 1;

/// The engine identity `tofu-db --build-info` prints, in the `tofu-db-build.v1`
/// framing `packages/tofu-manager/src` admits: the embedded source digest,
/// the package version, the embedded library allocator, and the block-store
/// features this engine reads (`store_features`, `contracts/storage_v2.json`
/// `nativeStoreFeatures`), so a deploy preflight can refuse an engine that
/// cannot read a store it would open.
pub fn build_info() -> serde_json::Value {
    let mut info = serde_json::json!({
        "format": "tofu-db-build.v1",
        "source_sha256": env!("TOFUDB_SOURCE_SHA256"),
        "version": env!("CARGO_PKG_VERSION"),
        "embedded_allocator": if cfg!(feature = "embedded-mimalloc") { "mimalloc" } else { "system" },
    });
    info[crate::generated_storage_v2::STORE_FEATURES_BUILD_INFO_KEY] =
        serde_json::json!(crate::generated_storage_v2::STORE_FEATURES);
    info
}

#[cfg(test)]
mod build_info_tests {
    /// R3 writes `blocks-overflow` once a shard directory refuses a name, and
    /// older engines read the blocks there as missing: the identity names the
    /// feature so a preflight can refuse them (docs/STORAGE_OPERATIONS.md,
    /// "Loose shards past a per-directory entry cap").
    #[test]
    fn build_info_lists_every_block_store_feature_this_engine_reads() {
        let info = super::build_info();
        assert_eq!(info["format"], "tofu-db-build.v1");
        // The feature and marker names are a contract with deploy preflights.
        assert_eq!(
            info["store_features"],
            serde_json::json!(["loose-overflow-v1"]),
            "{info}"
        );
        assert_eq!(crate::block::OVERFLOW_DIRECTORY, "blocks-overflow");
    }

    /// Every reported feature is read by this engine: a store using
    /// `loose-overflow-v1` serves a block from the feature's marker layout.
    /// Only the generated marker and generic store APIs appear here, so an
    /// engine whose reader was removed while the contract still claims the
    /// feature fails this specification instead of passing a deploy preflight.
    #[test]
    fn every_reported_store_feature_is_read() {
        use crate::block::BlockStore;
        use crate::generated_storage_v2::{LOOSE_OVERFLOW_DIRECTORY, STORE_FEATURES};
        use crate::vfs::{DeterministicVfs, OpenRequest, Vfs};
        use std::{path::Path, sync::Arc};
        assert_eq!(
            STORE_FEATURES,
            ["loose-overflow-v1"],
            "each feature needs its reading specification"
        );
        let vfs = DeterministicVfs::new(None);
        let root = Path::new("/data");
        vfs.create_dir(root).unwrap();
        let payload = b"a block served from the overflow layout".to_vec();
        let id = BlockStore::initialize_with_vfs(root, Arc::new(vfs.clone()))
            .unwrap()
            .put(&payload)
            .unwrap();
        let hex = id.to_hex();
        let primary = root
            .join("blocks")
            .join(&hex[..2])
            .join(format!("{hex}.blk"));
        let bytes = vfs
            .open(
                &primary,
                OpenRequest {
                    read: true,
                    ..OpenRequest::default()
                },
            )
            .unwrap()
            .read_all(1 << 20)
            .unwrap();
        let marker = root.join(LOOSE_OVERFLOW_DIRECTORY);
        let leaf = marker.join(&hex[..2]).join(&hex[2..4]);
        for directory in [marker.clone(), marker.join(&hex[..2]), leaf.clone()] {
            vfs.create_dir(&directory).unwrap();
        }
        let mut moved = vfs
            .open(
                &leaf.join(format!("{hex}.blk")),
                OpenRequest {
                    write: true,
                    create_new: true,
                    ..OpenRequest::default()
                },
            )
            .unwrap();
        moved.write_all_at(0, &bytes).unwrap();
        drop(moved);
        vfs.remove_file(&primary).unwrap();
        let reopened = BlockStore::open_with_vfs(root, Arc::new(vfs.clone())).unwrap();
        reopened.set_cache_capacity_bytes(0).unwrap();
        assert_eq!(reopened.get(id).unwrap(), payload);
    }
}
mod authority_admission;
pub use generated_tofudb_ir::{ACTIVE_LOG_CHECKPOINT_BYTES, ACTIVE_LOG_ROTATE_BYTES};

const _: () = {
    assert!(
        generated_tofudb_ir::EVENT_FORMAT_VERSION
            == tofu_contracts::storage_protocol::EVENT_FORMAT_VERSION
    );
    assert!(
        generated_tofudb_ir::MAX_TURN_PROJECTION_TEXT_APPEND_BYTES
            == tofu_contracts::storage_protocol::MAX_TURN_PROJECTION_TEXT_APPEND_BYTES
    );
};

#[cfg(feature = "native-runtime-checkpoints")]
mod checkpoint_registry;
#[cfg(feature = "native-runtime-checkpoints")]
mod checkpoint_runtime;
mod daemon_checkpoint;
pub mod native_checkpoint_store;
mod worker_control;

mod query_result_cache;
#[cfg(test)]
mod test_stop_vfs;
#[cfg(test)]
mod test_wal_gate_vfs;
