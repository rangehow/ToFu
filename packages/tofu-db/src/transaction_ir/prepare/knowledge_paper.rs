//! Execution arms for paper, raw archive, research, and knowledge domain steps.

use super::super::types::TransactionIrStep;
use super::PrepareContext;
use std::io;

pub(super) fn execute_step<F: Fn() -> bool>(
    ctx: &mut PrepareContext<'_, F>,
    step: &TransactionIrStep,
) -> io::Result<()> {
    match step {
        TransactionIrStep::ResearchDiscoveryBirth {
            request,
            updated_at_ms,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::research::discovery_birth::admit(
                ctx.database,
                ctx.transaction,
                request,
                *updated_at_ms,
            )?));
        }
        TransactionIrStep::ResearchDiscoveryHarvest {
            task,
            claim,
            updated_at_ms,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::research::discovery_birth::harvest(
                ctx.database,
                ctx.transaction,
                task,
                claim,
                *updated_at_ms,
            )?));
        }
        TransactionIrStep::ResearchSurveyMap {
            task,
            claim,
            command,
            updated_at_ms,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::research::survey_map::transition(
                ctx.database,
                ctx.transaction,
                task,
                claim,
                command.clone(),
                *updated_at_ms,
            )?));
        }
        TransactionIrStep::ResearchReviewTransition {
            task,
            command,
            updated_at_ms,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(
                crate::research::discovery_publication::transition_review(
                    ctx.database,
                    ctx.transaction,
                    task,
                    command,
                    *updated_at_ms,
                )?,
            ));
        }
        TransactionIrStep::ResearchIdeateTransition {
            task,
            claim,
            command,
            updated_at_ms,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::research::ideate_map::transition(
                ctx.database,
                ctx.transaction,
                task,
                claim,
                command.clone(),
                *updated_at_ms,
            )?));
        }
        TransactionIrStep::ResearchDiscoverySeeds {
            task,
            claim,
            version,
            seeds,
            rounds,
            updated_at_ms,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::research::discovery_birth::commit_seeds(
                ctx.database,
                ctx.transaction,
                task,
                claim,
                *version,
                seeds.clone(),
                rounds.clone(),
                *updated_at_ms,
            )?));
        }
        TransactionIrStep::ResearchDiscoveryPublication { task, evidence } => {
            crate::research::discovery_publication::verify(
                ctx.database,
                ctx.transaction,
                task,
                evidence,
            )?;
        }
        TransactionIrStep::Paper { request, slot } => {
            ctx.slots[*slot] = Some(crate::paper::execute(
                ctx.database,
                ctx.transaction,
                request,
            )?);
        }
        TransactionIrStep::PaperLibrary { request, slot } => {
            ctx.slots[*slot] = Some(crate::paper_library::execute(
                ctx.database,
                ctx.transaction,
                request,
            )?);
        }
        TransactionIrStep::PaperArtifact { request, slot } => {
            ctx.slots[*slot] = Some(crate::paper_artifact::execute(
                ctx.database,
                ctx.transaction,
                request,
            )?);
        }
        TransactionIrStep::PaperBuildArtifact { request, slot } => {
            ctx.slots[*slot] = Some(crate::paper_build_artifact::execute(
                ctx.database,
                ctx.transaction,
                request,
            )?);
        }
        TransactionIrStep::PaperDocument { request, slot } => {
            ctx.slots[*slot] = Some(crate::paper_document::execute(
                ctx.database,
                ctx.transaction,
                request,
            )?);
        }
        TransactionIrStep::PaperPodcast { request, slot } => {
            ctx.slots[*slot] = Some(crate::paper_podcast::execute(
                ctx.database,
                ctx.transaction,
                request,
            )?);
        }
        TransactionIrStep::RawArchive { request, slot } => {
            ctx.slots[*slot] = Some(crate::raw_archive::execute(
                ctx.database,
                ctx.transaction,
                request,
            )?);
        }
        TransactionIrStep::Research { request, slot } => {
            ctx.slots[*slot] = Some(crate::research::execute(
                ctx.database,
                ctx.transaction,
                request,
            )?);
        }
        TransactionIrStep::Knowledge { request, slot } => {
            ctx.slots[*slot] = Some(crate::knowledge::execute(
                ctx.database,
                ctx.transaction,
                request,
            )?);
        }
        _ => {
            return Err(super::super::helpers::invalid_data(format!(
                "step {step:?} dispatched to wrong prepare domain (knowledge_paper)"
            )));
        }
    }
    Ok(())
}
