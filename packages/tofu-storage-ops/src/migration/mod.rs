//! Offline Tofu-DB migration planner, row transforms, verifiers, and support modules.

pub mod documents;
pub mod helpers;
pub mod plan;
pub mod runner;
pub mod source_ops;
pub mod transcript;

use serde_json::Value;

use crate::rpc::{RpcError, RpcResult, RpcState};

pub fn dispatch(state: &mut RpcState, op: &str, payload: &Value) -> RpcResult<Value> {
    if op.starts_with("migration.transcript.") {
        return transcript::dispatch(state, op, payload);
    }
    match op {
        "migration.plan.build" => return plan::build_plan(payload),
        "migration.source.quote_ident" => return source_ops::op_quote_ident(payload),
        "migration.source.check_query_plan" => return source_ops::op_check_query_plan(payload),
        "migration.source.build_point_sql" => return source_ops::op_build_point_sql(payload),
        "migration.source.build_rows_sql" => return source_ops::op_build_rows_sql(payload),
        "migration.source.build_digest_sql" => return source_ops::op_build_digest_sql(payload),
        "migration.source.build_blob_sql" => return source_ops::op_build_blob_sql(payload),
        "migration.source.build_cell_metadata_sql" => {
            return source_ops::op_build_cell_metadata_sql(payload)
        }
        "migration.import.prepare_record" => return source_ops::op_prepare_record(payload),
        "migration.import.validate_catalog_page" => {
            return source_ops::op_validate_catalog_page(payload)
        }
        "migration.import.validate_record_catalog_page" => {
            return source_ops::op_validate_record_catalog_page(payload)
        }
        "migration.import.validate_conversation_page" => {
            return source_ops::op_validate_conversation_page(payload)
        }
        "migration.import.validate_trash_page" => {
            return source_ops::op_validate_trash_page(payload)
        }
        "migration.import.certify_rollback_verdict" => {
            return source_ops::op_certify_rollback_verdict(payload)
        }
        "migration.runner.plan" => return runner::op_plan(payload),
        _ => {}
    }
    if op.starts_with("migration.import.") {
        return documents::dispatch(op, payload);
    }
    if op.starts_with("migration.checkpoint.")
        || op.starts_with("migration.metadata.")
        || op.starts_with("migration.retired.")
        || op.starts_with("migration.retired_large.")
        || op.starts_with("migration.project_brain.")
        || op.starts_with("migration.search.")
        || op.starts_with("migration.transport.")
        || op.starts_with("migration.mirrors.")
        || op.starts_with("migration.coverage.")
        || op.starts_with("migration.offline.")
    {
        return helpers::dispatch(op, payload);
    }
    Err(RpcError::value(format!("unknown migration op: {op}")))
}
