//! Execution engine: the Rust owner of a Turn's agent loop (Phase 4 of
//! `docs/RUST_REWRITE_EVIDENCE.md`), replacing `lib/tasks_pkg` and the
//! execution part of `lib/agent_core` once parity is proven.
//!
//! Responsibility: run one accepted Turn attempt round by round — provider
//! request, stream outcome, tool dispatch with tool-effect intents, round
//! checkpoint, steer injection, compaction admission, cancellation — and
//! settle it exactly once. The core is sans-IO and deterministic: every side
//! effect goes through a port (`ports`). The parity boundary (`replay`)
//! runs scripted sessions, `process_recovery` answers SIGKILL/reopen crash
//! faults, `resident` hosts the loopback `command_control_v1` control server,
//! `provider_wire` supplies outbound HTTP/1.1 + HTTPS/TLS (`rustls`) streaming,
//! and `serve` wires the resident `tofu-engine serve` execution host daemon.
//!
//! Policy modules (pure, each pinned by the Python owner it replaces):
//! `abort` (ABORT_CAUSES), `cancel_cause` (why project work was cancelled
//! and who cancelled it), `settlement` (monotonic terminal, commit-then-
//! publish, terminal replay), `tool_effect` (intent before entry, outcome
//! classes, restart classification), `fallback` (content-filter fallback and
//! return to the primary), `steer` (queue, receipt bound, requeue/bounce),
//! `checkpoint` (rewind to the protocol-valid boundary, self-drain save),
//! `compaction` (admission without head truncation), and `redaction`
//! (credential redaction at tool settlement). `session` composes them into the loop.
//!
//! Dependencies: `tofu-contracts` (events_v1 types), the provider wire of this
//! crate, and the storage.v2 client through `ports::DurableStore`.

pub mod abort;
pub mod agent_runner;
pub mod cancel;
pub mod cancel_cause;
pub mod checkpoint;
mod client_tool_handoff;
pub mod compaction;
pub mod context;
pub mod context_registry;
pub mod cost;
pub mod delivery_fence;
pub mod events;
pub mod evidence_ledger;
pub mod execution_spec;
pub mod fallback;
pub mod headless_cli;
pub mod hooks_declarative;
pub mod intent_stall;
pub mod json_extract;
pub mod jsonl_session;
pub mod ledger_runtime;
pub mod limits;
pub mod memory_distill;
pub mod memory_index;
pub mod memory_store;
pub mod oauth;
pub mod ports;
pub mod process_recovery;
pub mod provider_adapters;
pub mod provider_routing;
pub mod provider_wire;
pub mod recovery;
pub mod redaction;
pub mod replay;
pub mod resident;
pub mod restart_drain;
pub mod scratch;
pub mod seal_codec;
pub mod serve;
pub mod session;
pub mod settlement;
pub mod steer;
pub mod stop_attribution;
pub mod storage_v2;
pub mod subagent_runner;
pub mod supply_broker;
pub(crate) mod tool_diagnostics;
pub mod tool_effect;
pub mod tool_output_budget;
pub mod tool_repair;
pub mod tools;
pub mod types;
#[cfg(windows)]
pub(crate) mod win32;
