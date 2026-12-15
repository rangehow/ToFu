//! Agent-native local delivery (`ship`) and isolated ephemeral live verification (`verify-live`).
//!
//! Why this exists:
//! - Agents previously shelved post-restart verification because shipping required
//!   navigating 6,600+ lines of interlocking Bash scripts, compiling all 4 Rust
//!   binaries unconditionally on every edit, reconciling contradictory status/receipt
//!   warnings, and risking the live port 15000 session from feature worktrees.
//! - `tofu-xtask verify-live` boots a real, isolated `tofu-server` on an ephemeral
//!   loopback port (`127.0.0.1:0`) with isolated data dir and the checkout's real
//!   `static/vite` bundle, runs `scripts/smoke_server.sh` plus declarative HTTP
//!   `--probe`s and `--verify-cmd`s, tests a real SIGTERM restart continuity cycle
//!   on the same data dir (asserting a fresh `bootId`), and cleans up automatically
//!   without ever touching port 15000.
//! - `tofu-xtask ship` uses the exact `cargo metadata --no-deps` package graph
//!   (`test_behavior::WorkspaceGraph`) to build ONLY the binaries affected since the
//!   running release (reusing untouched published binaries, or performing a
//!   zero-downtime frontend-only refresh with receipt attestation so `/api/health`
//!   stays green), publishes and restarts with persistent scratch, runs post-restart
//!   smoke + probes + verify commands with automatic rollback on failure, and emits
//!   one structured verdict (`--json` or concise summary).

mod deploy;
mod inspect;
mod planner;
mod probe;
mod publish;
#[cfg(test)]
mod tests_delivery;
#[cfg(test)]
mod tests_planner;
mod verify_live;

pub(crate) use deploy::run_ship;
pub(crate) use verify_live::run_verify_live;
