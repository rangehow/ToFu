//! Native checkpoint-journal ownership, bounded control, and session/task
//! terminal fences shared by `tofu-db` and `tofu-sql-authority`.
//! Domain services supply explicit storage authorities and resource budgets.
//! This crate owns no conversation, storage authority, provider or user globals.

pub mod agent_checkpoint;
pub mod checkpoint_control;
pub mod checkpoint_goal_claim;
pub mod checkpoint_goal_codec;
pub mod checkpoint_goal_consume;
pub mod checkpoint_goal_context;
pub mod checkpoint_goal_policy;
pub mod checkpoint_journal;
pub mod checkpoint_lineage;
pub mod checkpoint_writer;
pub mod execution_contract;
pub mod session;
pub mod task;

mod usage;

#[cfg(feature = "checkpoint-storage-abi")]
pub mod checkpoint_storage_abi;
#[cfg(feature = "checkpoint-storage-abi")]
mod joined_calls;
