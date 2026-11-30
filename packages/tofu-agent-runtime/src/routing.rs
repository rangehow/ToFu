//! Route purposes distinguish an agent turn from a model-level request.
//!
//! A runtime that can execute an agent turn is not automatically a valid engine
//! for title generation, embeddings, structured output, or Tofu's local L2
//! summarizer. Those callers require an explicit model-round runtime.

use crate::contracts::{RuntimeCapabilities, RuntimeError};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExecutionPurpose {
    AgentTurn,
    ModelRound,
    SupportTask,
    MultiAgentWorker,
}

pub fn require_runtime_for_purpose(
    capabilities: &RuntimeCapabilities,
    purpose: ExecutionPurpose,
) -> Result<(), RuntimeError> {
    match purpose {
        ExecutionPurpose::ModelRound | ExecutionPurpose::SupportTask => {
            capabilities.require("supports_model_round")
        }
        ExecutionPurpose::MultiAgentWorker => {
            if capabilities.supports_model_round || capabilities.supports_background_execution {
                Ok(())
            } else {
                Err(RuntimeError::unsupported("supports_background_execution"))
            }
        }
        ExecutionPurpose::AgentTurn => Ok(()),
    }
}
