//! Execution arms for project dispatch, recent projects, project brain, workspaces, and automation steps.

use super::super::helpers::invalid_input;
use super::super::types::TransactionIrStep;
use super::PrepareContext;
use serde_json::json;
use std::io;

pub(super) fn execute_step<F: Fn() -> bool>(
    ctx: &mut PrepareContext<'_, F>,
    step: &TransactionIrStep,
) -> io::Result<()> {
    match step {
        TransactionIrStep::IntegrationWorkspace { request, slot } => {
            ctx.slots[*slot] = Some(crate::integration_workspace::execute(
                ctx.database,
                ctx.transaction,
                request,
            )?);
        }
        TransactionIrStep::AutomationSkillSourceUpdate { request, slot } => {
            ctx.slots[*slot] = Some(Some(crate::automation_skill_source::execute(
                ctx.database,
                ctx.transaction,
                request,
            )?));
        }
        TransactionIrStep::AutomationProjectUpdate { request, slot } => {
            ctx.slots[*slot] = Some(Some(crate::automation_project::execute(
                ctx.database,
                ctx.transaction,
                request,
            )?));
        }
        TransactionIrStep::AutomationDefinitionUpdate { request, slot } => {
            ctx.slots[*slot] = Some(Some(crate::automation_definition::execute(
                ctx.database,
                ctx.transaction,
                request,
            )?));
        }
        TransactionIrStep::AutomationEventSettle { request, slot } => {
            ctx.slots[*slot] = Some(Some(crate::automation_events::execute(
                ctx.database,
                ctx.transaction,
                request,
            )?));
        }
        TransactionIrStep::AutomationDefinitionDraftGuard { key } => {
            crate::automation_definition::guard_draft(ctx.database, ctx.transaction, key)?;
        }
        TransactionIrStep::AutomationRunMutation {
            request,
            advance,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::automation_run::execute(
                ctx.database,
                ctx.transaction,
                request,
                *advance,
            )?));
        }
        TransactionIrStep::AutomationRunCancel { request, slot } => {
            ctx.slots[*slot] = Some(Some(crate::automation_run::cancel(
                ctx.database,
                ctx.transaction,
                request,
            )?));
        }
        TransactionIrStep::AutomationRunApprove { request, slot } => {
            ctx.slots[*slot] = Some(Some(crate::automation_approval::approve(
                ctx.database,
                ctx.transaction,
                request,
            )?));
        }
        TransactionIrStep::VerifyProjectLinkedRework {
            project,
            assignment,
        } => {
            crate::turn::project_birth::verify_linked_rework(
                ctx.database,
                ctx.transaction,
                project,
                assignment,
            )?;
        }
        TransactionIrStep::ProjectDispatchCutover {
            project,
            committed_at_ms,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::project_dispatch_cutover::advance(
                ctx.database,
                ctx.transaction,
                project,
                *committed_at_ms,
            )?));
        }
        TransactionIrStep::ProjectModelSettlement {
            project,
            settlement,
            committed_at_ms,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::turn::project_birth::settle_model_request(
                ctx.database,
                ctx.transaction,
                project,
                settlement,
                *committed_at_ms,
            )?));
        }
        TransactionIrStep::ProjectFileGrantEffect {
            project,
            effect,
            committed_at_ms,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::turn::project_birth::apply_file_grant_effect(
                ctx.database,
                ctx.transaction,
                project,
                effect,
                *committed_at_ms,
            )?));
        }
        TransactionIrStep::RecentProjectList { slot } => {
            ctx.slots[*slot] = Some(Some(crate::recent_project::list(
                ctx.database,
                ctx.transaction,
            )?));
        }
        TransactionIrStep::RecentProjectTouch {
            path,
            last_used,
            updated_at_ms,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::recent_project::touch(
                ctx.database,
                ctx.transaction,
                path,
                *last_used,
                *updated_at_ms,
            )?));
        }
        TransactionIrStep::RecentProjectTouchMany {
            paths,
            last_used,
            updated_at_ms,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::recent_project::touch_many(
                ctx.database,
                ctx.transaction,
                paths,
                *last_used,
                *updated_at_ms,
            )?));
        }
        TransactionIrStep::RecentProjectClear { slot } => {
            ctx.slots[*slot] = Some(Some(crate::recent_project::clear(
                ctx.database,
                ctx.transaction,
            )?));
        }
        TransactionIrStep::ProjectRelink {
            old_path,
            new_path,
            updated_at_ms,
            slot,
        } => {
            let project = crate::recent_project::relink(
                ctx.database,
                ctx.transaction,
                old_path,
                new_path,
                *updated_at_ms,
            )?;
            let brain_moved = crate::project_brain::relink_scope(
                ctx.database,
                ctx.transaction,
                old_path,
                new_path,
                *updated_at_ms,
            )?;
            let (conversations_moved, trashed_conversations_moved) =
                crate::conversation_header::relink_project_settings(
                    ctx.database,
                    ctx.transaction,
                    old_path,
                    new_path,
                    *updated_at_ms,
                )?;
            ctx.slots[*slot] = Some(Some(
                serde_json::to_vec(&json!({
                    "project": project,
                    "projectBrainMoved": brain_moved,
                    "conversationsMoved": conversations_moved,
                    "trashedConversationsMoved": trashed_conversations_moved,
                }))
                .map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "project relink response cannot be encoded",
                    )
                })?,
            ));
        }
        TransactionIrStep::ProjectBrainGet { project_key, slot } => {
            ctx.slots[*slot] = Some(Some(crate::project_brain::get(
                ctx.database,
                ctx.transaction,
                project_key,
            )?));
        }
        TransactionIrStep::ProjectBrainActiveList { slot } => {
            ctx.slots[*slot] = Some(Some(crate::project_brain::list_active(
                ctx.database,
                ctx.transaction,
            )?));
        }
        TransactionIrStep::ProjectBrainRecoverySnapshot {
            slot,
            cursor,
            include_cancelled,
        } => {
            ctx.slots[*slot] = Some(Some(crate::project_brain::recovery_snapshot(
                ctx.database,
                ctx.transaction,
                cursor.as_ref(),
                *include_cancelled,
            )?));
        }
        TransactionIrStep::ProjectBrainRebuild {
            project_key,
            timestamp,
            slot,
        } => {
            ctx.slots[*slot] = Some(Some(crate::project_brain::rebuild(
                ctx.database,
                ctx.transaction,
                project_key,
                *timestamp,
            )?));
        }
        TransactionIrStep::ProjectBrainCommand {
            project_key,
            action,
            payload_json,
            timestamp,
            slot,
        } => {
            let payload = serde_json::from_slice(payload_json)
                .ok()
                .and_then(|value: serde_json::Value| value.as_object().cloned())
                .ok_or_else(|| invalid_input("Project Brain payload is malformed"))?;
            ctx.slots[*slot] = Some(Some(crate::project_brain::command(
                ctx.database,
                ctx.transaction,
                &crate::project_brain::CommandRequest {
                    project_key: project_key.clone(),
                    action: *action,
                    payload,
                    timestamp: *timestamp,
                },
            )?));
        }
        _ => {
            return Err(super::super::helpers::invalid_data(format!(
                "step {step:?} dispatched to wrong prepare domain (workspace_project)"
            )));
        }
    }
    Ok(())
}
