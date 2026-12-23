//! Validation rules for project dispatch, recent projects, project brain, workspaces, and automation steps.

use super::super::helpers::{invalid_input, validate_worker_job_slot};
use super::super::types::TransactionIrStep;
use super::ValidationState;
use crate::generated_tofudb_ir::MAX_RECENT_PROJECT_PATH_CHARACTERS;
use std::io;

pub(super) fn validate_step(
    ctx: &mut ValidationState<'_>,
    step: &TransactionIrStep,
) -> io::Result<()> {
    match step {
        TransactionIrStep::RecentProjectList { slot }
        | TransactionIrStep::RecentProjectClear { slot } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
        }
        TransactionIrStep::VerifyProjectLinkedRework {
            project,
            assignment,
        } => {
            if project.trim().is_empty()
                || project.contains('\0')
                || project.chars().count()
                    > crate::generated_project_dispatch_storage::PROJECT_PATH_CHARACTERS
                || assignment["request"]["projectPath"] != project.as_str()
            {
                return Err(invalid_input("Invalid project rework witness"));
            }
            let encoded = serde_json::to_vec(assignment)
                .map_err(|_| invalid_input("Invalid project rework witness"))?;
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(encoded.len())
                .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
        }
        TransactionIrStep::ProjectDispatchCutover {
            project,
            committed_at_ms,
            slot,
        } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized
                || project.trim().is_empty()
                || project.contains('\0')
                || project.chars().count()
                    > crate::generated_project_dispatch_storage::PROJECT_PATH_CHARACTERS
                || *committed_at_ms == 0
            {
                return Err(invalid_input("Invalid project dispatch cutover step"));
            }
            *initialized = true;
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(project.len())
                .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
        }
        TransactionIrStep::ProjectModelSettlement {
            project,
            settlement,
            committed_at_ms,
            slot,
        } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized
                || project.trim().is_empty()
                || project.contains('\0')
                || project.chars().count()
                    > crate::generated_project_dispatch_storage::PROJECT_PATH_CHARACTERS
                || !settlement.valid()
                || *committed_at_ms == 0
            {
                return Err(invalid_input("Invalid project model settlement step"));
            }
            *initialized = true;
            let bytes = serde_json::to_vec(settlement).map_err(io::Error::other)?;
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(project.len())
                .and_then(|count| count.checked_add(bytes.len()))
                .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
        }
        TransactionIrStep::ProjectFileGrantEffect {
            project,
            effect,
            committed_at_ms,
            slot,
        } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized
                || project.trim().is_empty()
                || project.contains('\0')
                || project.chars().count()
                    > crate::generated_project_dispatch_storage::PROJECT_PATH_CHARACTERS
                || !effect.valid()
                || *committed_at_ms == 0
            {
                return Err(invalid_input("Invalid project file effect step"));
            }
            *initialized = true;
            let bytes = serde_json::to_vec(effect).map_err(io::Error::other)?;
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(project.len())
                .and_then(|count| count.checked_add(bytes.len()))
                .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
        }
        TransactionIrStep::RecentProjectTouch {
            path,
            updated_at_ms,
            slot,
            ..
        } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            if path.is_empty()
                || path.chars().count() > MAX_RECENT_PROJECT_PATH_CHARACTERS
                || *updated_at_ms == 0
            {
                return Err(invalid_input("invalid recent-project touch step"));
            }
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(path.len())
                .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
        }
        TransactionIrStep::ProjectRelink {
            old_path,
            new_path,
            updated_at_ms,
            slot,
        } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            if old_path.is_empty()
                || old_path.chars().count() > MAX_RECENT_PROJECT_PATH_CHARACTERS
                || new_path.is_empty()
                || new_path.chars().count() > MAX_RECENT_PROJECT_PATH_CHARACTERS
                || old_path == new_path
                || *updated_at_ms == 0
            {
                return Err(invalid_input("invalid project relink step"));
            }
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(old_path.len())
                .and_then(|bytes| bytes.checked_add(new_path.len()))
                .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
        }
        TransactionIrStep::IntegrationWorkspace { request, slot } => {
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
        TransactionIrStep::ProjectBrainCommand {
            project_key,
            payload_json,
            timestamp,
            slot,
            ..
        } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            if crate::project_brain::normalize_project_key(project_key).as_deref()
                != Some(project_key.as_str())
                || *timestamp > i64::MAX as u64
                || !serde_json::from_slice::<serde_json::Value>(payload_json)
                    .is_ok_and(|value| value.is_object())
            {
                return Err(invalid_input("invalid Project Brain command step"));
            }
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(project_key.len())
                .and_then(|bytes| bytes.checked_add(payload_json.len()))
                .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
        }
        TransactionIrStep::ProjectBrainActiveList { slot }
        | TransactionIrStep::ProjectBrainRecoverySnapshot { slot, .. } => {
            if let TransactionIrStep::ProjectBrainRecoverySnapshot {
                cursor: Some(cursor),
                ..
            } = step
            {
                cursor.validate(ctx.ir.owner_user_id)?;
                ctx.literal_bytes = ctx
                    .literal_bytes
                    .checked_add(cursor.project_key.len())
                    .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
            }
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
        }
        TransactionIrStep::ProjectBrainRebuild {
            project_key,
            timestamp,
            slot,
        } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            if crate::project_brain::normalize_project_key(project_key).as_deref()
                != Some(project_key.as_str())
                || *timestamp > i64::MAX as u64
            {
                return Err(invalid_input("invalid Project Brain rebuild step"));
            }
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(project_key.len())
                .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
        }
        TransactionIrStep::ProjectBrainGet { project_key, slot } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            if crate::project_brain::normalize_project_key(project_key).as_deref()
                != Some(project_key.as_str())
            {
                return Err(invalid_input("invalid Project Brain get step"));
            }
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(project_key.len())
                .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
        }
        TransactionIrStep::RecentProjectTouchMany {
            paths,
            updated_at_ms,
            slot,
            ..
        } => {
            let initialized = ctx.initialized_slots.get_or_insert(*slot);
            if *initialized {
                return Err(invalid_input("Transaction IR initializes a slot twice"));
            }
            *initialized = true;
            if paths.is_empty()
                || paths.iter().any(|path| {
                    path.is_empty() || path.chars().count() > MAX_RECENT_PROJECT_PATH_CHARACTERS
                })
                || paths
                    .iter()
                    .collect::<std::collections::BTreeSet<_>>()
                    .len()
                    != paths.len()
                || *updated_at_ms == 0
            {
                return Err(invalid_input("invalid recent-project batch touch step"));
            }
            ctx.literal_bytes = paths
                .iter()
                .try_fold(ctx.literal_bytes, |bytes, path| {
                    bytes.checked_add(path.len())
                })
                .ok_or_else(|| invalid_input("Transaction IR literal byte count overflow"))?;
        }
        TransactionIrStep::AutomationSkillSourceUpdate { request, slot } => {
            validate_worker_job_slot(&mut ctx.initialized_slots, *slot)?;
            request.validate(ctx.ir.owner_user_id, u64::MAX)?;
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(request.literal_bytes()?)
                .ok_or_else(|| invalid_input("skill source literal bytes exceed bound"))?;
        }
        TransactionIrStep::AutomationProjectUpdate { request, slot } => {
            validate_worker_job_slot(&mut ctx.initialized_slots, *slot)?;
            request.validate(ctx.ir.owner_user_id, u64::MAX)?;
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(request.literal_bytes()?)
                .ok_or_else(|| invalid_input("project registration literal bytes exceed bound"))?;
        }
        TransactionIrStep::AutomationDefinitionUpdate { request, slot } => {
            validate_worker_job_slot(&mut ctx.initialized_slots, *slot)?;
            request.validate(ctx.ir.owner_user_id, u64::MAX)?;
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(request.literal_bytes()?)
                .ok_or_else(|| invalid_input("publication literal bytes exceed bound"))?;
        }
        TransactionIrStep::AutomationEventSettle { request, slot } => {
            validate_worker_job_slot(&mut ctx.initialized_slots, *slot)?;
            request.validate(ctx.ir.owner_user_id, u64::MAX)?;
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(request.literal_bytes()?)
                .ok_or_else(|| invalid_input("event settlement literal bytes exceed bound"))?;
        }
        TransactionIrStep::AutomationDefinitionDraftGuard { key } => {
            if key.is_empty() || key.chars().count() > 512 {
                return Err(invalid_input("invalid draft key"));
            }
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(key.len())
                .ok_or_else(|| invalid_input("draft guard literal bytes exceed bound"))?;
        }
        TransactionIrStep::AutomationRunCancel { request, slot } => {
            validate_worker_job_slot(&mut ctx.initialized_slots, *slot)?;
            request.validate(ctx.ir.owner_user_id, u64::MAX)?;
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(request.literal_bytes()?)
                .ok_or_else(|| {
                    invalid_input("automation cancellation literal bytes exceed bound")
                })?;
        }
        TransactionIrStep::AutomationRunApprove { request, slot } => {
            validate_worker_job_slot(&mut ctx.initialized_slots, *slot)?;
            request.validate(ctx.ir.owner_user_id, u64::MAX)?;
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(request.literal_bytes()?)
                .ok_or_else(|| invalid_input("automation approval literal bytes exceed bound"))?;
        }
        TransactionIrStep::AutomationRunMutation {
            request,
            advance,
            slot,
        } => {
            validate_worker_job_slot(&mut ctx.initialized_slots, *slot)?;
            request.validate(*advance, ctx.ir.owner_user_id, u64::MAX)?;
            ctx.literal_bytes = ctx
                .literal_bytes
                .checked_add(request.literal_bytes()?)
                .ok_or_else(|| invalid_input("automation literal bytes exceed bound"))?;
        }
        _ => {
            return Err(super::super::helpers::invalid_data(format!(
                "step {step:?} dispatched to wrong validate domain (workspace_project)"
            )));
        }
    }
    Ok(())
}
