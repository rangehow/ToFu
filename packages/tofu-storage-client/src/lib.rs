//! Application-side storage.v2 client: transport, request policy, redaction
//! and semantic operation adapters.
//!
//! Entry point: [`StorageV2Client`]. Modules: `client` (replay, deadlines,
//! health, commit watches), `pool` (demand sessions), `session` (one
//! authenticated connection), `semantics` (owner injection and notices),
//! `redaction` (write-time credential redaction), `checkpoint` (instance-bound
//! checkpoint control) and `contract` (constants from `contracts/*.json`).

#[cfg(feature = "async")]
mod async_mux;
mod cancel;
mod checkpoint;
mod client;
mod connection_file;
pub mod contract;
mod error;
mod model_routing_secrets;
pub mod policy;
mod pool;
pub mod redaction;
pub mod semantics;
mod session;
mod sql_session;
pub mod swarm_archive;
mod timed_lock;
pub mod trading_archive;
pub mod trading_replay_job;

pub use cancel::Cancellation;
pub use client::{
    ClientConfig, RetryNotice, RuntimeRecovery, StorageBackend, StorageObserver, StorageV2Client,
    WriteRedactor, SLOW_RPC_WARN,
};
pub use connection_file::{
    parse_configured_scope_id, read_admitted_connection_file, read_connection_file,
    read_connection_file_for_owner, validate_connection_file_for_owner,
    validated_connection_scope_sha256, ADMITTED_STORAGE_SCOPE_ENV,
};
pub use error::{StorageError, StorageResult};
pub use model_routing_secrets::{ModelRoutingKnownSecrets, CREDIT_ROTATION_STAGE_PREFIX};
pub use policy::{
    compose_stage_budget, compose_stage_deadline, storage_write_deadline,
    transient_retry_attempt_limit, transient_retry_backoff, AttemptDecision, AttemptFailure,
    AttemptKind, FailureOrigin, StopReason, StorageServiceObservations, DEFAULT_TRANSIENT_DELAYS_S,
    TRANSIENT_STORAGE_CODES,
};
pub use pool::PoolSnapshot;
pub use redaction::{
    CredentialFiles, CredentialRedactor, KnownCredentialRedactor, OwnerCredentialSource,
    VaultReadError,
};
pub use semantics::{SqlDialectFamily, StorageCapabilities};
