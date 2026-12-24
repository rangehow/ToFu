//! Bounded, owner-scoped Transaction IR and its sole authority interpreter.
//!
//! Semantic compilers produce this concrete IR after validating their wire
//! payload. The interpreter opens one OCC transaction, evaluates reads and
//! conditional writes in order, derives the response, and atomically attaches
//! the command receipt and logical outbox record. No compiler receives direct
//! access to physical pages, WAL records, or blob paths. Private IrResponse
//! certificates follow actual immutable output; any mutable slot access invalidates
//! them. execute_transaction_ir_with_json_proof exposes this to semantic validation.

mod helpers;
mod prepare;
mod response;
mod slots;
mod types;
mod validate;

use std::io;
use std::time::Duration;

use crate::authority::AuthorityDatabase;
#[cfg(test)]
use crate::entity::EntityKey;
#[cfg(test)]
use crate::generated_storage_operations::StorageOperationKind;
pub use crate::generated_tofudb_ir::MAX_ENTITY_RANGE_ROWS;

#[cfg(test)]
pub(crate) use prepare::prepare_execution_frame_ir_with_deadline;
pub(crate) use prepare::{prepare_transaction_ir_with_deadline, PreparedTransactionIr};
pub(crate) use response::IrResponse;
pub use types::{
    EntityWriteCondition, IndexedStreamAppendItem, IndexedStreamRetentionClass, TransactionIr,
    TransactionIrCommandEffects, TransactionIrResult, TransactionIrStep,
};

impl TransactionIr {
    pub fn validate(&self) -> io::Result<()> {
        validate::validate(self)
    }
}

pub fn execute_transaction_ir(
    database: &mut AuthorityDatabase,
    ir: &TransactionIr,
) -> io::Result<Vec<u8>> {
    execute_transaction_ir_with_notices(database, ir, &mut Vec::new())
}

pub(crate) fn execute_transaction_ir_with_notices(
    database: &mut AuthorityDatabase,
    ir: &TransactionIr,
    notices: &mut Vec<crate::authority::ConversationCommitNotice>,
) -> io::Result<Vec<u8>> {
    // Callers without a live request deadline (offline tooling, tests) get an
    // unbounded budget, preserving the pre-deadline-guard behavior exactly.
    execute_transaction_ir_with_deadline(database, ir, notices, Duration::MAX)
}

pub(crate) fn execute_transaction_ir_with_deadline(
    database: &mut AuthorityDatabase,
    ir: &TransactionIr,
    notices: &mut Vec<crate::authority::ConversationCommitNotice>,
    deadline_budget: Duration,
) -> io::Result<Vec<u8>> {
    execute_transaction_ir_with_json_proof(database, ir, notices, deadline_budget)
        .map(IrResponse::into_bytes)
}

pub(crate) fn execute_transaction_ir_with_json_proof(
    database: &mut AuthorityDatabase,
    ir: &TransactionIr,
    notices: &mut Vec<crate::authority::ConversationCommitNotice>,
    deadline_budget: Duration,
) -> io::Result<IrResponse> {
    let prepared = prepare_transaction_ir_with_deadline(database, ir, deadline_budget)?;
    if let Some(transaction) = prepared.transaction {
        let _commit_timer =
            crate::fsync_stats::StageTimer::new(crate::fsync_stats::STAGE_IR_COMMIT);
        notices.extend(database.commit(transaction)?.conversation_notices);
    }
    Ok(prepared.response)
}

#[cfg(test)]
mod tests;

#[cfg(test)]
#[path = "../transaction_ir_query_cache_tests.rs"]
mod transaction_ir_query_cache_tests;
