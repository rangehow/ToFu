//! External agent runtime contracts, context handoff and vendor CLI adapters.
//!
//! A subscription is a purchased plan, an access method is how one account is
//! authorized, a model is a model, and a runtime is the engine that executes an
//! agent turn. This crate owns the runtime layer so model routing keeps one
//! model identity whether reached through Tofu or through a vendor CLI.
//!
//! Entry points: [`contracts`], [`context`], [`routing`], [`session`],
//! [`transition`], [`pool`], [`scope`], [`codex`], [`claude`], and [`acp`].
//! Invoked in-process by `tofu-core-rs` (and also available as a local stdio
//! JSON-RPC binary); it owns no conversation or storage authority and never
//! reads vendor credential material.

pub mod acp;
pub mod approval;
pub mod claude;
pub mod codex;
pub mod context;
pub mod contracts;
pub mod pool;
pub mod process;
pub mod registry;
pub mod routing;
pub mod scope;
pub mod session;
pub mod transition;

pub use approval::{
    ExternalInteractionKind, ExternalInteractionRequest, ExternalRuntimeInteractionBridge,
};
pub use claude::ClaudeSteerHandle;
pub use contracts::{
    ContextAuthority, EventKind, ExecutionOrigin, RuntimeBinding, RuntimeCapabilities,
    RuntimeError, RuntimeEvent, RuntimeModel, RuntimeProbe, RuntimeSession, RuntimeTurnResult,
    RuntimeUsage, TurnRequest, TurnStatus,
};
pub use pool::{PoolAttachment, PoolKey, PooledRuntime, RuntimeSessionPool};
pub use registry::{
    all_specs, discover_installed_clis, discover_installed_clis_in_env, find_cli_executable,
    find_cli_executable_in_env, find_spec_by_driver, find_spec_by_subscription, is_acp_driver,
    resolve_pair, AcpModelSelectMethod, ExternalProtocol, ExternalRuntimeSpec, InstalledCliInfo,
    CUSTOM_ACP_DRIVER,
};
pub use transition::{
    decide_session_transition, HandoffStrategy, SessionTransition, SessionTransitionState,
    SessionTransitionTarget, TransitionRejectReason,
};
