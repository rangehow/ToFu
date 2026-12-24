//! Non-generic serde codec boundaries for [`crate::generated_events_v1::ContractedEvent`].
//!
//! `ContractedEvent` is an internally-tagged enum with dozens of struct
//! variants. Calling `serde_json::from_value::<ContractedEvent>` or
//! `serde_json::to_value::<ContractedEvent>` from downstream crates forces
//! rustc to monomorphize every `ContentDeserializer` struct visitor inside
//! that downstream crate's CGU on every edit. Keeping these `#[inline(never)]`
//! entry points in `tofu-contracts` compiles those visitors once in this
//! stable crate instead of re-compiling ~5 MiB of LLVM IR in `tofu-core-rs`.

use serde_json::Value;

use crate::generated_events_v1::ContractedEvent;

/// Validate and normalize one wire event JSON object through `ContractedEvent`.
#[inline(never)]
pub fn admit_event_value(event: Value) -> Result<Value, serde_json::Error> {
    let typed: ContractedEvent = serde_json::from_value(event)?;
    serde_json::to_value(typed)
}

/// Serialize a typed [`ContractedEvent`] to wire JSON.
#[inline(never)]
pub fn event_to_value(event: ContractedEvent) -> Result<Value, serde_json::Error> {
    serde_json::to_value(event)
}
