//! `execution_host`: the resident Rust execution owner inside `tofu-server`.
//!
//! Responsibility: accept owner-scoped start/steer/abort/background-command/event
//! operations, run each accepted Turn on the `tofu-core-rs` agent loop in its own
//! OS thread, and expose a typed boundary for the HTTP front and other native
//! owners. Nothing spawns any external interpreter host.
//!
//! Entry points:
//! - [`NativeExecutionHost`] / [`ExecutionHostPort`]: admission, live steer,
//!   Stop, terminal status and shutdown.
//! - [`CoreSessionLauncher`] / [`EnginePortsFactory`]: the engine driver and
//!   the composed provider/tool/durable-store/redactor ports.
//! - [`NativeEnginePortsFactory`]: the production factory over the shared
//!   storage.v2 authority and `tofu-core-rs` provider wire.
//!
//! Invariants:
//! - every operation takes an explicit `owner_user_id`; a foreign task reads as
//!   `task_not_found`, never as another owner's work;
//! - a duplicate start of the same attempt returns an idempotent receipt and
//!   never starts a second engine loop;
//! - durable task/event state stays with the existing `DurableStore` and
//!   `EventSink` owners; the host keeps only live control planes and compact
//!   settled receipts;
//! - no `std::process` or Python fallback exists in this crate.

pub mod compaction_worker;
pub mod dag_pulse;
pub mod direct_billing;
pub mod engine;
pub mod error;
pub mod host;
pub mod ops;
pub mod push_sink;
pub mod storage;
pub mod storage_fence;
pub mod task;

pub use compaction_worker::{
    deliver_summary_delta, deliver_summary_done, deliver_summary_failed, deliver_summary_start,
    push_compaction_event_hook, ClientCompactionStorage, CompactionEventHook, CompactionStorage,
    CompactionSummarizer, LedgerStorageConfig, NoModelSummarizer, ProviderCompactionSummarizer,
    ResidentCompactionWorker, StorageLedgerPort, COMPACTION_PUSH_CHANNEL,
    COMPACTION_WORKER_THREADS,
};
pub use engine::{
    ControlEventSink, CoreSessionLauncher, EmbeddedApprovalGate, EnginePorts, EnginePortsFactory,
    NullEventSink, PreparedLaunch, SessionLauncher, TeeSink,
};
pub use error::{HostError, OWNER};
pub use host::{wait_for_terminal, NativeExecutionHost, TaskRemoval, HOST_REASON};
pub use ops::{
    is_supported, AbortReceipt, AbortRequest, BackgroundCommandRequest, EventRequest,
    ExecutionHostPort, HostCapability, Operation, StartReceipt, StartRequest, SteerReceipt,
    SteerRequest, TaskIdentity, TaskSnapshot, FORMAT,
};
pub use push_sink::{
    deliver_swarm_autocontinue_started, deliver_swarm_complete, deliver_swarm_started,
    PushHubEventSink, CHAT_PUSH_CHANNEL, SWARM_PUSH_CHANNEL,
};
pub use storage::{FnEnginePortsFactory, NativeEngineConfig, NativeEnginePortsFactory};
pub use storage_fence::{
    is_transient_storage_unavailable, FenceDecision, StorageReadinessFence, StorageReadinessState,
    TransientFailureAction,
};
pub use task::{SessionReport, TaskControl, TaskStatus, ToolCallReport};
pub use tofu_core_rs::engine::cancel::CancelToken;
pub use tofu_core_rs::engine::ports::EventSink;
pub use tofu_core_rs::engine::types::{Message, ReasoningBlock, Role, ToolCall};
