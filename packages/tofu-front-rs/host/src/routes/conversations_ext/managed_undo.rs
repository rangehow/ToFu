//! Undo or redo one managed write using the owned Attempt and project journal.

use std::{io, path::Path};

use super::*;
use crate::routes::conversations::prepare_public_point_turn;
use crate::routes::RouteStorageError;
use tofu_conversation_sync::command_policy::{
    merge_file_changes_settlement, plan_file_changes_transition,
};
use tofu_project::file_undo_journal::{UndoJournal, UndoQuote};
use tofu_project::file_write_journal::MAX_IMAGE_BYTES;
use tofu_resource_fabric::migration::{FileAccess, ScopedFilesystem};

pub(in crate::routes) enum UndoError {
    Stale,
    Changed,
    Journal(io::Error),
    Storage(RouteStorageError),
}

impl UndoError {
    pub(in crate::routes) fn into_problem(
        self,
        method: &Method,
        path: &str,
        request_id: &str,
    ) -> Response<BoxBody> {
        let (code, detail) = match self {
            Self::Storage(error) => {
                return v4_storage_problem(method, &error, path, request_id, false)
            }
            Self::Stale => (
                "stale_projection",
                "The Turn projection revision has changed",
            ),
            Self::Changed => (
                "file_history_image_changed",
                "The current file or retained write evidence has changed",
            ),
            Self::Journal(error) if error.kind() == io::ErrorKind::WouldBlock => (
                "file_history_busy",
                "A project file operation is still running",
            ),
            Self::Journal(error) => {
                eprintln!(
                    "Managed file history reconciliation failed: {:?}",
                    error.kind()
                );
                (
                    "file_history_reconciliation_required",
                    "The retained file change could not be reconciled",
                )
            }
        };
        v4_problem_with_code(method, StatusCode::CONFLICT, code, detail, path, request_id)
    }
}

#[allow(clippy::too_many_arguments)]
pub(in crate::routes) async fn apply(
    routes: &NativeRoutes,
    principal: &AuthContext,
    owner: i64,
    conversation: &str,
    turn_id: &str,
    turn: &Value,
    operation: &str,
    command: &str,
    revision: u64,
) -> Result<Option<Value>, UndoError> {
    let block = &turn["projection"]["fileChanges"];
    let (pending_state, target_state, redo_of) = if operation == "redo" {
        let Some(source) = block["effect"]["undoReceipt"].as_str() else {
            return Ok(None);
        };
        ("redoing", "applied", Some(source))
    } else {
        ("undoing", "undone", None)
    };
    let Some((quote, reference)) = prove_quote(
        routes,
        principal,
        owner,
        conversation,
        turn_id,
        turn,
        command,
        revision,
        redo_of,
    )
    .await?
    else {
        return Ok(None);
    };
    if matches_state(turn, &quote, target_state) {
        let receipt = quote
            .read_settled_receipt(&routes.data_dir(), &reference)
            .map_err(UndoError::Journal)?;
        if let Some(effect) = receipt.filter(|effect| *effect == block["effect"]) {
            return reply(routes, owner, conversation, turn.clone(), effect, true)
                .await
                .map(Some);
        }
    }
    let journal = match UndoJournal::open(&routes.data_dir(), quote, &reference) {
        Ok(Some(journal)) => journal,
        Ok(None) => return Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(UndoError::Journal(error)),
    };
    let reservation = journal.reservation().map_err(UndoError::Journal)?;
    let resuming = reservation.is_some();
    let applied = journal.applied().map_err(UndoError::Journal)?;
    if applied.is_some() && !resuming {
        return Err(UndoError::Changed);
    }
    if resuming
        && matches_state(turn, &journal.quote, target_state)
        && turn["projection"]["fileChanges"]["effect"] == json!(applied)
    {
        let Some(effect) = applied else {
            return Err(UndoError::Changed);
        };
        return reply(routes, owner, conversation, turn.clone(), effect, true)
            .await
            .map(Some);
    }
    if applied.is_none()
        && (journal.superseded || journal.has_other_intent().map_err(UndoError::Journal)?)
    {
        return Err(UndoError::Changed);
    }
    let relative = journal.quote.path.as_str();
    let root = Path::new(&journal.quote.workspace);
    let root_identity = journal.quote.root_identity;
    let pending_revision = revision.checked_add(1).ok_or(UndoError::Stale)?;
    let pending = if resuming
        && matches_state(turn, &journal.quote, pending_state)
        && turn["projectionRevision"] == pending_revision
        && reservation.as_ref() == Some(&turn["projection"]["fileChanges"])
    {
        turn.clone()
    } else {
        if turn["projectionRevision"] != revision {
            return Err(UndoError::Stale);
        }
        if journal
            .source_undo_command
            .as_deref()
            .is_some_and(|source| block["commandId"] != source)
        {
            return Err(UndoError::Changed);
        }
        let mut eligible = turn.clone();
        eligible["projection"]["fileChanges"]["undoAvailable"] = json!(true);
        let eligible_obj = eligible.as_object().ok_or(UndoError::Changed)?;
        let plan = plan_file_changes_transition(operation, command, eligible_obj, true)
            .map_err(|_| UndoError::Changed)?;
        if plan["needsPendingWrite"] != true || applied.is_some() {
            return Err(UndoError::Changed);
        }
        let (current, _) =
            with_scope(root, relative, root_identity, |fs| read_image(fs, relative))?;
        if !journal.current_matches(&current) {
            return Err(UndoError::Changed);
        }
        let mut projection = plan["pendingProjection"].clone();
        projection["fileChanges"]["undoAvailable"] = json!(false);
        let mut effect = json!({
            "resumeRequest": {"commandId":command,"expectedProjectionRevision":revision},
        });
        if let Some(source) = redo_of {
            effect["undoReceipt"] = json!(source);
        }
        projection["fileChanges"]["effect"] = effect;
        let expected = &projection["fileChanges"];
        journal.reserve(expected).map_err(UndoError::Journal)?;
        let result = update(routes, owner, &journal, revision, &projection, "prepare").await;
        let pending = refresh(routes, owner, &journal).await?;
        if pending["projectionRevision"] != pending_revision
            || pending["projection"]["fileChanges"] != *expected
            || pending["currentAttemptId"] != journal.quote.attempt
        {
            return Err(result
                .err()
                .map(UndoError::Storage)
                .unwrap_or(UndoError::Stale));
        }
        pending
    };

    // Match the full server-approved block after the current Attempt and revision
    // are re-read. The path lock also fences intervening managed writes.
    let fresh = refresh(routes, owner, &journal).await?;
    if fresh["projectionRevision"] != pending_revision
        || fresh["status"] != "completed"
        || !matches_state(&fresh, &journal.quote, pending_state)
        || fresh["projection"]["fileChanges"] != pending["projection"]["fileChanges"]
    {
        return Err(UndoError::Stale);
    }

    let effect = if let Some(effect) = applied {
        effect
    } else {
        with_scope(root, relative, root_identity, |fs| restore(fs, &journal))?
    };
    let fresh_obj = fresh.as_object().ok_or(UndoError::Stale)?;
    let mut projection =
        merge_file_changes_settlement(fresh_obj, command, target_state, Some(&effect), None)
            .map_err(|_| UndoError::Stale)?;
    if let Some(block) = projection.get_mut("fileChanges") {
        block["undoAvailable"] = json!(effect["undoReceipt"].is_string());
    }
    let result = update(
        routes,
        owner,
        &journal,
        pending_revision,
        &Value::Object(projection),
        "settle",
    )
    .await;
    let settled = refresh(routes, owner, &journal).await?;
    if !matches_state(&settled, &journal.quote, target_state)
        || settled["projectionRevision"].as_u64() != pending_revision.checked_add(1)
        || settled["projection"]["fileChanges"]["effect"] != effect
    {
        return Err(result
            .err()
            .map(UndoError::Storage)
            .unwrap_or(UndoError::Stale));
    }
    routes.notify_conv_changed(owner, conversation, None, false);
    reply(routes, owner, conversation, settled, effect, resuming)
        .await
        .map(Some)
}

/// Restore a browser request for a pending command from before the request
/// was published in the Turn. Only the private reservation can prove the quote.
pub(in crate::routes) async fn attach_legacy_file_history_resume(
    routes: &NativeRoutes,
    principal: &AuthContext,
    owner: i64,
    conversation: &str,
    turn: &mut Value,
) {
    let block = &turn["projection"]["fileChanges"];
    if block["undoAvailable"] != false
        || turn["conversationId"] != conversation
        || turn["status"] != "completed"
        || !principal.has_scope("chat")
    {
        return;
    }
    let redo_of = match block["state"].as_str() {
        Some("undoing") if block["effect"].is_null() => None,
        Some("redoing")
            if block["effect"]
                .as_object()
                .is_some_and(|effect| effect.len() == 1) =>
        {
            let Some(source) = block["effect"]["undoReceipt"].as_str() else {
                return;
            };
            Some(source)
        }
        _ => return,
    };
    // The adjacent revision only locates a candidate reservation. The complete
    // private quote and persisted pending block decide whether it can be shown.
    let (Some(turn_id), Some(command), Some(revision)) = (
        turn["turnId"].as_str(),
        block["commandId"].as_str().filter(|id| !id.is_empty()),
        turn["projectionRevision"]
            .as_u64()
            .and_then(|pending| pending.checked_sub(1)),
    ) else {
        return;
    };

    let Ok(Some((quote, reference))) = prove_quote(
        routes,
        principal,
        owner,
        conversation,
        turn_id,
        turn,
        command,
        revision,
        redo_of,
    )
    .await
    else {
        return;
    };
    let Ok(Some(reservation)) = quote.read_pending_reservation(&routes.data_dir(), &reference)
    else {
        return;
    };
    if reservation != *block {
        return;
    }
    turn["projection"]["fileChanges"]["effect"]["resumeRequest"] =
        json!({"commandId":quote.command,"expectedProjectionRevision":quote.revision});
}

#[allow(clippy::too_many_arguments)]
async fn prove_quote(
    routes: &NativeRoutes,
    principal: &AuthContext,
    owner: i64,
    conversation: &str,
    turn_id: &str,
    turn: &Value,
    command: &str,
    revision: u64,
    redo_of: Option<&str>,
) -> Result<Option<(UndoQuote, Value)>, UndoError> {
    let block = &turn["projection"]["fileChanges"];
    let Some(files) = block["files"].as_array().filter(|files| files.len() == 1) else {
        return Ok(None);
    };
    let file = &files[0];
    let (Some(relative), Some(workspace), Some(write_id), Some(attempt), Some(task)) = (
        file["path"].as_str(),
        file["rootPath"].as_str(),
        file["changeId"].as_str(),
        turn["currentAttemptId"].as_str(),
        block["taskId"].as_str(),
    ) else {
        return Ok(None);
    };
    if turn["status"] != "completed"
        || block["truncated"] == true
        || task != format!("conversation-attempt:{attempt}")
        || tofu_project::undo_intents_core::wi_validate_relative_path(&json!(relative)).is_err()
    {
        return Ok(None);
    }
    let attempt_doc = routes
        .query(
            "turn.attempt.get",
            fields(json!({
                "attempt_id":attempt,"user_id":owner,"include_execution_config":true
            })),
        )
        .await
        .map_err(UndoError::Storage)?;
    if attempt_doc["attemptId"] != attempt
        || attempt_doc["taskId"] != task
        || attempt_doc["conversationId"] != conversation
        || attempt_doc["turnId"] != turn_id
        || attempt_doc["status"] != "completed"
    {
        return Ok(None);
    }
    let (Ok(owner_id), Some(config)) = (u64::try_from(owner), attempt_doc["config"].as_object())
    else {
        return Ok(None);
    };
    if !super::turn_submit::verify_managed_owner_workspace(
        routes,
        principal,
        config,
        owner_id,
        conversation,
    )
    .is_some_and(|root| root.to_str() == Some(workspace))
    {
        return Ok(None);
    };
    let tenant = match super::turn_submit::attended_tenant(routes, principal, owner) {
        Ok(tenant) => tenant,
        Err(_) => return Ok(None),
    };

    let Some(reference) = proof(routes, owner, task, write_id).await? else {
        return Ok(None);
    };
    let Some(root_identity) = pair(&reference["rootIdentity"]) else {
        return Ok(None);
    };
    let quote = UndoQuote {
        owner: owner_id,
        tenant,
        conversation: conversation.into(),
        turn: turn_id.into(),
        attempt: attempt.into(),
        task: task.into(),
        workspace: workspace.into(),
        root_identity,
        path: relative.into(),
        write_id: write_id.into(),
        command: command.into(),
        revision,
        redo_of: redo_of.map(str::to_owned),
    };
    Ok(Some((quote, reference)))
}

fn with_scope<T>(
    root: &Path,
    relative: &str,
    expected_root: [u64; 2],
    run: impl FnOnce(&ScopedFilesystem<'_>) -> Result<T, UndoError>,
) -> Result<T, UndoError> {
    let authorize = |access: FileAccess<'_>| match access {
        FileAccess::Read(path) | FileAccess::Write(path) if path == relative => Ok(()),
        _ => Err(io::ErrorKind::PermissionDenied.into()),
    };
    let fs = ScopedFilesystem::open(root, &authorize).map_err(|_| UndoError::Changed)?;
    if fs.root_identity().map_err(UndoError::Journal)? != expected_root {
        return Err(UndoError::Changed);
    }
    run(&fs)
}

fn restore(fs: &ScopedFilesystem<'_>, journal: &UndoJournal) -> Result<Value, UndoError> {
    let relative = &journal.quote.path;
    let (current, identity) = read_image(fs, relative)?;
    let stage = format!(".tofu_atomic_{}", journal.operation);
    let applied = if let Some(intent) = journal.intent().map_err(UndoError::Journal)? {
        let staged = pair(&intent["stagedIdentity"]).ok_or(UndoError::Changed)?;
        if identity == staged && current == journal.replacement {
            fs.sync_file_parent(relative, journal.quote.root_identity)
                .map_err(UndoError::Journal)?;
        } else {
            if !journal.current_matches(&current) {
                return Err(UndoError::Changed);
            }
            fs.resume_journaled_file(
                relative,
                &current,
                &journal.replacement,
                journal.quote.root_identity,
                &stage,
                staged,
            )
            .map_err(UndoError::Journal)?;
        }
        staged
    } else {
        if !journal.current_matches(&current) {
            return Err(UndoError::Changed);
        }
        let mut staged = None;
        fs.replace_journaled_file(
            relative,
            &current,
            &journal.replacement,
            journal.quote.root_identity,
            &stage,
            &mut |identity| {
                journal.prepare(&current, &stage, identity)?;
                staged = Some(identity);
                Ok(())
            },
        )
        .map_err(UndoError::Journal)?;
        staged.ok_or(UndoError::Changed)?
    };
    journal
        .record_applied(&journal.replacement, applied)
        .map_err(UndoError::Journal)
}

fn read_image(fs: &ScopedFilesystem<'_>, relative: &str) -> Result<(Vec<u8>, [u64; 2]), UndoError> {
    fs.read_edit_preimage_and_identity(relative, MAX_IMAGE_BYTES)
        .map_err(|_| UndoError::Changed)
}

fn pair(value: &Value) -> Option<[u64; 2]> {
    let [device, inode] = value.as_array()?.as_slice() else {
        return None;
    };
    Some([device.as_u64()?, inode.as_u64()?])
}

fn matches_state(turn: &Value, quote: &UndoQuote, state: &str) -> bool {
    let block = &turn["projection"]["fileChanges"];
    turn["currentAttemptId"] == quote.attempt
        && block["taskId"] == quote.task
        && block["state"] == state
        && block["commandId"] == quote.command
        && block["files"][0]["changeId"] == quote.write_id
        && block["files"][0]["path"] == quote.path
        && block["files"][0]["rootPath"] == quote.workspace
}

async fn proof(
    routes: &NativeRoutes,
    owner: i64,
    task: &str,
    write_id: &str,
) -> Result<Option<Value>, UndoError> {
    let mut after = 0;
    let mut entered = None;
    let mut returned = false;
    // The event authority paginates the exact completed task in sequence order.
    const AUTHORITY_PAGE: u32 = 500;
    loop {
        let events = routes
            .query(
                "event.list",
                fields(json!({
                    "user_id":owner,"task_id":task,"after_sequence":after,"limit":AUTHORITY_PAGE
                })),
            )
            .await
            .map_err(UndoError::Storage)?;
        let Some(rows) = events.as_array() else {
            return Ok(None);
        };
        if rows.is_empty() {
            break;
        }
        for row in rows {
            let Some(sequence) = row["sequence"]
                .as_u64()
                .filter(|sequence| *sequence > after)
            else {
                return Ok(None);
            };
            after = sequence;
            let event = &row["event"];
            let effect = &event["executionEffect"];
            if event["type"] != "tool_effect" || effect["recovery"] == "read_only" {
                continue;
            }
            if effect["operationId"] != write_id
                || !event["toolName"]
                    .as_str()
                    .is_some_and(tofu_contracts::project_file_write::supports_managed_replacement)
            {
                return Ok(None);
            }
            let reference = &effect["reconciliation"];
            if effect["state"] == "entered" && reference["kind"] == "project_file_write" {
                if entered
                    .as_ref()
                    .is_some_and(|previous| previous != reference)
                {
                    return Ok(None);
                }
                entered = Some(reference.clone());
            }
            if effect["state"] == "returned"
                && event["isError"] == false
                && entered.as_ref() == Some(reference)
            {
                returned = true;
            }
        }
    }
    Ok(entered.filter(|_| returned))
}

async fn refresh(
    routes: &NativeRoutes,
    owner: i64,
    journal: &UndoJournal,
) -> Result<Value, UndoError> {
    routes.query("turn.get", fields(json!({
        "conversation_id":journal.quote.conversation,"user_id":owner,"turn_id":journal.quote.turn
    }))).await.map_err(UndoError::Storage)
}

async fn update(
    routes: &NativeRoutes,
    owner: i64,
    journal: &UndoJournal,
    revision: u64,
    projection: &Value,
    phase: &str,
) -> Result<Value, RouteStorageError> {
    let operation = if journal.quote.redo_of.is_some() {
        "redo"
    } else {
        "undo"
    };
    routes.command("turn.projection.update", fields(json!({
        "conversation_id":journal.quote.conversation,"user_id":owner,"turn_id":journal.quote.turn,
        "expected_projection_revision":revision,"projection":projection,"preserve_activity":false
    })), Some(format!("managed-file-{operation}:{}:{phase}", journal.operation))).await
}

async fn reply(
    routes: &NativeRoutes,
    owner: i64,
    conversation: &str,
    mut turn: Value,
    effect: Value,
    replay: bool,
) -> Result<Value, UndoError> {
    let meta = load_conversation_meta(routes, owner, conversation, false)
        .await
        .map_err(UndoError::Storage)?
        .ok_or(UndoError::Stale)?;
    let revision = meta["metadata"]["rev"].as_u64().ok_or(UndoError::Stale)?;
    if !prepare_public_point_turn(&mut turn) {
        return Err(UndoError::Stale);
    }
    Ok(
        json!({"turn":turn,"conversationRevision":revision,"effect":effect,"idempotentReplay":replay}),
    )
}

fn fields(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}
