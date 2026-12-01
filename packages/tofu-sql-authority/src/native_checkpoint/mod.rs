//! Native SQL checkpoint controller and service (`contracts/native_checkpoint_storage_abi_v1.json`).
//!
//! Ports `lib/storage_authority_sql/native_checkpoint*.py` and
//! `lib/native_binary/__init__.py::_seal`: strict environment admission,
//! sealed `memfd_create` + SHA-256 + `dlopen` C ABI v3 loading, lazy
//! condvar-joined initialization, active-call teardown barrier, thread-local
//! reentrancy refusal, SQLite row/handoff/Goal transaction callbacks, and
//! transactional logical outbox proof capture.

pub mod callbacks;
pub mod config;
pub mod controller;
pub mod loader;
pub mod service;

pub use config::NativeCheckpointConfiguration;
pub use controller::{NativeControlError, NativeSqlCheckpoint};
pub use service::NativeCheckpointService;

pub const ABI_VERSION: u32 = 3;
pub const CALLBACK_FORMAT: &str = "tofu.native-checkpoint-storage/v1";
pub const ENVELOPE_BYTES: usize = 4096;
pub const REQUEST_DOCUMENT_SLOTS: usize = 3;
pub const REQUEST_IDENTITY_ESCAPE_SLOTS: usize = 32;

pub const HEADERS_NS: &str = "native_sql_checkpoint_headers_v1";
pub const SNAPSHOTS_NS: &str = "native_sql_checkpoint_snapshots_v1";
pub const FENCES_NS: &str = "native_sql_checkpoint_replay_fences_v1";

pub const STATUS_OK: u32 = 0;
pub const STATUS_INVALID: u32 = 1;
pub const STATUS_UNKNOWN_HANDLE: u32 = 2;
pub const STATUS_BUFFER_SMALL: u32 = 3;
pub const STATUS_INTERNAL: u32 = 4;
pub const STATUS_BUSY: u32 = 5;
pub const STATUS_EXPIRED: u32 = 6;
pub const STATUS_CONFLICT: u32 = 7;
pub const STATUS_INELIGIBLE: u32 = 8;
pub const STATUS_OVERSIZE: u32 = 9;

pub const ENV_NAME: &str = "TOFU_STORAGE_NATIVE_CHECKPOINT";
pub const CONFIG_FORMAT: &str = "tofu.sql-native-checkpoint/v1";
pub const CONFIG_MAX_BYTES: usize = 16_384;
pub const TRANSPORT_OWNER_FIELD: &str = "owner_user_id";
pub const CHECKPOINT_DOCUMENT_MAX_BYTES: usize = 8 * 1024 * 1024;

pub const TRANSPORT_FORMAT: &str = "tofu.native-checkpoint-transport/v1";
pub const CAPABILITIES_OPERATION: &str = "native_checkpoint.capabilities";
pub const CONTROL_OPERATION: &str = "native_checkpoint.control";

pub const REPLAY_FORMAT: &str = "tofu.native-sql-checkpoint-replay/v1";

pub const OPERATIONS: &[&str] = &[
    "begin",
    "complete",
    "create",
    "finish",
    "forget",
    "frontier",
    "goal_claim",
    "goal_handoff",
    "handoff",
    "invoice",
    "load",
    "pending",
    "recover",
    "release",
    "seal",
];

pub fn status_name(status: u32) -> &'static str {
    match status {
        STATUS_OK => "ok",
        STATUS_INVALID => "invalid",
        STATUS_UNKNOWN_HANDLE => "unknown_handle",
        STATUS_BUFFER_SMALL => "buffer_small",
        STATUS_INTERNAL => "internal",
        STATUS_BUSY => "busy",
        STATUS_EXPIRED => "expired",
        STATUS_CONFLICT => "conflict",
        STATUS_INELIGIBLE => "ineligible",
        STATUS_OVERSIZE => "oversize",
        _ => "unknown",
    }
}
