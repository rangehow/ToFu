//! Validation rules for paper, raw archive, research, and knowledge domain steps.

use super::super::helpers::{invalid_input, validate_worker_job_slot};
use super::super::types::TransactionIrStep;
use super::ValidationState;
use std::io;

pub(super) fn validate_step(
    ctx: &mut ValidationState<'_>,
    step: &TransactionIrStep,
) -> io::Result<()> {
    match step {
        TransactionIrStep::Paper { request, slot } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(request.validate()?)
                .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
        }
        TransactionIrStep::PaperLibrary { request, slot } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(request.validate()?)
                .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
        }
        TransactionIrStep::PaperArtifact { request, slot } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(request.validate()?)
                .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
        }
        TransactionIrStep::PaperBuildArtifact { request, slot } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(request.validate()?)
                .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
        }
        TransactionIrStep::PaperDocument { request, slot } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(request.validate()?)
                .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
        }
        TransactionIrStep::PaperPodcast { request, slot } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(request.validate()?)
                .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
        }
        TransactionIrStep::RawArchive { request, slot } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            // Compressed bodies are bounded blob inputs. Count only
            // routing metadata against the inline IR literal budget.
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(request.validate()?)
                .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
        }
        TransactionIrStep::Research { request, slot } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            // Report/workspace bodies are separately bounded blob
            // inputs rather than inline Transaction IR literals.
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(request.validate()?)
                .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
        }
        TransactionIrStep::Knowledge { request, slot } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            // Document/chunk bodies are separately bounded blob
            // inputs rather than inline Transaction IR literals.
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(request.validate()?)
                .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
        }
        TransactionIrStep::ResearchDiscoveryBirth { request, slot, .. } => {
            if ctx.ir.operation != "record.put"
                || !tofu_contracts::research_discovery_birth::valid_request(request)
            {
                return Err(invalid_input("Invalid Research discovery admission"));
            }
            validate_worker_job_slot(&mut ctx.initialized_slots, *slot)?;
        }
        TransactionIrStep::ResearchDiscoveryHarvest {
            task, claim, slot, ..
        } => {
            if ctx.ir.operation != "record.put"
                || !task.starts_with("research-")
                || task.len() > 160
            {
                return Err(invalid_input("Invalid Research discovery harvest"));
            }
            claim.validate()?;
            validate_worker_job_slot(&mut ctx.initialized_slots, *slot)?;
        }
        TransactionIrStep::ResearchSurveyMap {
            task, claim, slot, ..
        } => {
            if ctx.ir.operation != "record.put"
                || !task.starts_with("research-")
                || task.len() > 160
            {
                return Err(invalid_input("Invalid Research Survey map"));
            }
            claim.validate()?;
            validate_worker_job_slot(&mut ctx.initialized_slots, *slot)?;
        }
        TransactionIrStep::ResearchReviewTransition { task, slot, .. } => {
            if ctx.ir.operation != "record.put"
                || task.is_empty()
                || task.len() > 160
                || !task
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
            {
                return Err(invalid_input("Invalid Research review transition"));
            }
            validate_worker_job_slot(&mut ctx.initialized_slots, *slot)?;
        }
        TransactionIrStep::ResearchIdeateTransition {
            task, claim, slot, ..
        } => {
            if ctx.ir.operation != "record.put"
                || !task.starts_with("research-")
                || task.len() > 160
            {
                return Err(invalid_input("Invalid Research ideate transition"));
            }
            claim.validate()?;
            validate_worker_job_slot(&mut ctx.initialized_slots, *slot)?;
        }
        TransactionIrStep::ResearchDiscoverySeeds {
            task, claim, slot, ..
        } => {
            if ctx.ir.operation != "record.put"
                || !task.starts_with("research-")
                || task.len() > 160
            {
                return Err(invalid_input("Invalid Research discovery seeds"));
            }
            claim.validate()?;
            validate_worker_job_slot(&mut ctx.initialized_slots, *slot)?;
        }
        TransactionIrStep::ResearchDiscoveryPublication { task, .. } => {
            if ctx.ir.operation != "record.put"
                || task.is_empty()
                || task.len() > 160
                || !task
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
            {
                return Err(invalid_input("Invalid Discovery publication guard"));
            }
        }
        _ => {
            return Err(super::super::helpers::invalid_data(format!(
                "step {step:?} dispatched to wrong validate domain (knowledge_paper)"
            )));
        }
    }
    let identity_bytes = match step {
        TransactionIrStep::ResearchDiscoveryBirth { request, .. } => {
            serde_json::to_vec(request).map_err(io::Error::other)?.len()
        }
        TransactionIrStep::ResearchDiscoveryHarvest { task, claim, .. } => {
            task.len() + claim.worker_id.len()
        }
        TransactionIrStep::ResearchSurveyMap {
            task,
            claim,
            command,
            ..
        } => {
            task.len()
                + claim.worker_id.len()
                + serde_json::to_vec(command).map_err(io::Error::other)?.len()
        }
        TransactionIrStep::ResearchReviewTransition { task, command, .. } => {
            task.len() + serde_json::to_vec(command).map_err(io::Error::other)?.len()
        }
        TransactionIrStep::ResearchIdeateTransition {
            task,
            claim,
            command,
            ..
        } => {
            task.len()
                + claim.worker_id.len()
                + serde_json::to_vec(command).map_err(io::Error::other)?.len()
        }
        TransactionIrStep::ResearchDiscoverySeeds {
            task, claim, seeds, ..
        } => {
            task.len() + claim.worker_id.len() + seeds.iter().map(|seed| seed.len()).sum::<usize>()
        }
        TransactionIrStep::ResearchDiscoveryPublication { task, evidence } => {
            task.len() + evidence.request_digest.len() + evidence.stages_digest.len()
        }
        _ => 0,
    };
    ctx.literal_bytes = ctx
        .literal_bytes
        .checked_add(identity_bytes)
        .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
    Ok(())
}
