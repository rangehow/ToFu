#![forbid(unsafe_code)]
//! `tofu-server`: one Rust process that composes the native HTTP front and its
//! explicit gaps.
//!
//! Responsibility: start without a Python backend for the indexed API surface
//! by wiring the owners that already exist:
//! - HTTP transport, auth gate, native routes and conversation SSE from
//!   `tofu-front-host` (routes are reused, never reimplemented);
//! - the loopback storage.v2 client from `tofu-storage-client` (one shared
//!   session pool) and `tofu-front-host`'s push wake hub;
//! - process lifecycle state ([`lifecycle`]), the launcher's instance lock
//!   ([`instance_lock`]), and a manager boundary ([`manager`]) that names the
//!   external `tofu-manager` supervisor as the restart owner instead of
//!   pretending to replace it;
//! - a resident native execution owner ([`native_execution`],
//!   `execution_host`) for `native-turn` start/abort over the
//!   `tofu-core-rs` agent loop; unsupported execution operations stay typed
//!   `501`s and never spawn Python.
//!
//! The server runs `standalone`: a named `TOFU_FRONT_UPSTREAM` is a typed
//! configuration error, unclaimed paths are `404`, a TLS request is refused,
//! and nothing proxies to or spawns Python. It is the production entrypoint
//! behind `tofu-manager`, `tofu serve`, the `server.py` exec shim, the
//! supervisord template and the Docker image. Entry points: [`compose`],
//! [`server::run_serve`], [`server::run_check`].
//!
//! Known gaps are recorded in `docs/ARCHITECTURE.md`, "Rust-only server
//! composition": scheduler/background/external-event execution, multi-owner
//! fan-out, the WS `/api/push` socket door, manager-owned restart/rollback,
//! and TLS termination.

pub mod composition;
pub mod config;
mod direct_chat_billing;
mod direct_model_price;
pub mod dispatch_effects;
pub mod engine;
pub mod execution;
pub mod execution_host;
pub mod instance_lock;
mod integration_service;
#[cfg(unix)]
mod knowledge_enrichment;
pub mod lifecycle;
pub mod live_attempts;
pub mod local_kernel;
pub mod logging;
pub mod manager;
mod manual_compaction;
mod metered_text;
pub mod native_execution;
pub mod server;
pub mod storage;
#[cfg(test)]
pub(crate) mod test_support;
mod timer_model_check;
mod timer_schedule;

#[cfg(unix)]
mod antigravity_install;
mod browser_bridge;
mod cloudflared_install;
mod motion_subtitles;
mod oci_runtime;
mod opencode_install;
mod plan_quota_network;
mod presentation_preview;
mod research_protocol_draft;
mod resource_network;
mod slide_page_inventory;
#[cfg(target_os = "linux")]
mod slide_page_patch;
mod slide_templates;
mod trading_asset_search;
mod trading_provider_history;

pub use composition::{compose, BootReport, Composition};
pub use config::{ConfigError, ServerConfig, StorageConfig};
pub use engine::{
    EngineCapability, EngineError, EngineOwner, EnginePort, EngineRoundReceipt, EngineRoundRequest,
    UnavailableEngine,
};
pub use execution::{
    ExecutionCapability, ExecutionError, ExecutionGate, ExecutionOwner, ExecutionPort,
    ExecutionReceipt, ExecutionRequest, UnavailableExecution,
};
pub use instance_lock::{InstanceLock, LockError};
pub use lifecycle::{Lifecycle, LifecycleState};
pub use logging::{LogLevel, Logger};
pub use manager::{ExternalSupervisor, ManagerError, ManagerKind, ManagerPort, ManagerStatus};
pub use native_execution::NativeExecution;
pub use storage::{OpenedStorage, StorageError, StorageMode};

/// Typed startup/serve failure. Configuration and storage errors are rendered
/// by the binary and exit non-zero; nothing is downgraded to a fallback owner.
#[derive(Debug)]
pub enum ServerError {
    Config(ConfigError),
    Storage(StorageError),
    /// Another live process owns this data root.
    Lock(LockError),
    /// The retained front host rejected its explicit configuration.
    Host(String),
    /// The listener could not bind.
    Bind(std::io::Error),
    /// The accept loop ended with a transport error.
    Serve(String),
}

impl std::fmt::Display for ServerError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Config(error) => write!(formatter, "configuration: {error}"),
            Self::Storage(error) => write!(formatter, "{error}"),
            Self::Lock(error) => write!(formatter, "{error}"),
            Self::Host(detail) => write!(formatter, "front host composition: {detail}"),
            Self::Bind(error) => write!(formatter, "listener bind failed: {error}"),
            Self::Serve(detail) => write!(formatter, "serve loop failed: {detail}"),
        }
    }
}

impl std::error::Error for ServerError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Config(error) => Some(error),
            Self::Storage(error) => Some(error),
            Self::Lock(error) => Some(error),
            Self::Bind(error) => Some(error),
            Self::Host(_) | Self::Serve(_) => None,
        }
    }
}

impl From<LockError> for ServerError {
    fn from(error: LockError) -> Self {
        Self::Lock(error)
    }
}

impl From<ConfigError> for ServerError {
    fn from(error: ConfigError) -> Self {
        Self::Config(error)
    }
}

impl From<StorageError> for ServerError {
    fn from(error: StorageError) -> Self {
        Self::Storage(error)
    }
}
