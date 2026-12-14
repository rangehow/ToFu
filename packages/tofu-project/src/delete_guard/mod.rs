//! Pure-Rust port of the literal shell-state abstract interpreter,
//! catastrophic-delete guard, and shared delete-target resolver from
//! `packages/tofu-project/src` (lines 3526–6729).

mod builtins;
mod command_dispatch;
mod control_flow;
mod directory;
mod judge;
mod lattice;
mod param_expand;
mod producers;
mod state;
#[cfg(test)]
mod tests;
mod word_scan;

pub use judge::{
    catastrophic_delete_detail, could_run_delete, delete_refusal_message, resolve_delete_targets,
    ResolvedDeleteTarget,
};
