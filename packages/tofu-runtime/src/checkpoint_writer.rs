//! Runtime adapter for the shared kernel writer-death proof.

use crate::checkpoint_journal::Error;
use serde_json::Value;
use tofu_process_identity::checkpoint_writer as proof;

pub use proof::capture;

fn runtime_error(error: proof::Error) -> Error {
    match error {
        proof::Error::Invalid => Error::Invalid,
        proof::Error::Storage => Error::Storage,
    }
}

pub fn quiescent(identity: &Value) -> Result<bool, Error> {
    proof::quiescent(identity).map_err(runtime_error)
}

pub fn legacy_research_writer_quiescent(identity: &Value) -> Result<bool, Error> {
    proof::legacy_research_writer_quiescent(identity).map_err(runtime_error)
}
