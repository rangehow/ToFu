//! Undo or redo one or more managed writes using the owned Attempt and project journal.

use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;

use base64::{engine::general_purpose::STANDARD, Engine};
use rustix::fs::{
    flock, fstat, fsync, linkat, mkdirat, open, openat, statat, unlinkat, AtFlags, Dir, FileType,
    FlockOperation, Mode, OFlags,
};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::*;
use crate::routes::conversations::prepare_public_point_turn;
use crate::routes::RouteStorageError;
use tofu_conversation_sync::command_policy::{
    merge_file_changes_settlement, plan_file_changes_transition,
};
use tofu_project::file_undo_journal::{UndoJournal, UndoQuote};
use tofu_project::file_write_journal::{HistoryLock, MAX_IMAGE_BYTES};
use tofu_project::modifications_cmd_core::md5_hex;
use tofu_project::undo_intents_core::{
    blake2b_256_hex, wi_validate_record, wi_validate_relative_path,
};
use tofu_resource_fabric::migration::{FileAccess, FileCreationConflict, ScopedFilesystem};

const DIRECTORY_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

#[cfg_attr(test, derive(Debug))]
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

// Keep existing replacement receipts in their original journal. Creations
// need the batch journal even for one file because one side has no image.
fn uses_single_replacement_journal(files: &[Value]) -> bool {
    matches!(files, [file] if file["action"] != "created")
}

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
    let Some(files) = block["files"].as_array() else {
        return Ok(None);
    };
    match files.as_slice() {
        [] => Ok(None),
        files if uses_single_replacement_journal(files) => {
            apply_single(
                routes,
                principal,
                owner,
                conversation,
                turn_id,
                turn,
                operation,
                command,
                revision,
                pending_state,
                target_state,
                redo_of,
            )
            .await
        }
        _ => {
            apply_multi(
                routes,
                principal,
                owner,
                conversation,
                turn_id,
                turn,
                operation,
                command,
                revision,
                pending_state,
                target_state,
                redo_of,
            )
            .await
        }
    }
}

/// Replay the current task-scoped receipt without opening a mutation journal.
pub(in crate::routes) async fn replay_project_command(
    routes: &NativeRoutes,
    principal: &AuthContext,
    owner: i64,
    conversation: &str,
    turn_id: &str,
    turn: &Value,
    operation: &str,
) -> Result<Option<Value>, UndoError> {
    let block = &turn["projection"]["fileChanges"];
    let command = block["commandId"]
        .as_str()
        .filter(|id| !id.is_empty())
        .ok_or(UndoError::Changed)?;
    let adjacent = turn["projectionRevision"]
        .as_u64()
        .and_then(|revision| revision.checked_sub(2))
        .ok_or(UndoError::Stale)?;
    let prefix = if operation == "undo" {
        "project-file-undo:"
    } else {
        "project-file-redo:"
    };
    let hint = command
        .strip_prefix(prefix)
        .and_then(|revision| revision.parse::<u64>().ok())
        .filter(|revision| *revision < adjacent);
    let redo_of = match operation {
        "undo" if block["state"] == "undone" => None,
        "redo" if block["state"] == "applied" => Some(
            block["effect"]["undoReceipt"]
                .as_str()
                .ok_or(UndoError::Changed)?,
        ),
        _ => return Err(UndoError::Changed),
    };
    let Some(files) = block["files"].as_array().filter(|files| !files.is_empty()) else {
        return Ok(None);
    };
    let data_root = routes.data_dir();
    let effect = block["effect"].clone();
    let read = if uses_single_replacement_journal(files) {
        let Some((quote, reference)) = prove_quote(
            routes,
            principal,
            owner,
            conversation,
            turn_id,
            turn,
            command,
            adjacent,
            redo_of,
        )
        .await?
        else {
            return Ok(None);
        };
        crate::spawn_blocking(move || {
            read_project_command_receipt(
                &data_root,
                &quote.workspace,
                &quote,
                hint,
                &effect,
                |revision| {
                    let mut exact = quote.clone();
                    exact.revision = revision;
                    exact.read_settled_receipt(&data_root, &reference)
                },
            )
        })
        .await
    } else {
        let Some((quote, references)) = prove_multi_quote(
            routes,
            principal,
            owner,
            conversation,
            turn_id,
            turn,
            command,
            adjacent,
            redo_of,
        )
        .await?
        else {
            return Ok(None);
        };
        crate::spawn_blocking(move || {
            read_project_command_receipt(
                &data_root,
                &quote.workspace,
                &quote,
                hint,
                &effect,
                |revision| {
                    let mut exact = quote.clone();
                    exact.revision = revision;
                    exact.read_settled_receipt(&data_root, &references)
                },
            )
        })
        .await
    };
    let receipt = read
        .map_err(|error| UndoError::Journal(io::Error::other(error)))?
        .map_err(UndoError::Journal)?
        .ok_or(UndoError::Changed)?;
    reply(routes, owner, conversation, turn.clone(), receipt, true)
        .await
        .map(Some)
}

fn read_project_command_receipt(
    data_root: &Path,
    workspace: &str,
    quote: &impl Serialize,
    hint: Option<u64>,
    effect: &Value,
    read_exact: impl Fn(u64) -> io::Result<Option<Value>>,
) -> io::Result<Option<Value>> {
    let expected_quote = serde_json::to_value(quote)?;
    let adjacent = expected_quote["revision"]
        .as_u64()
        .ok_or_else(invalid_journal)?;
    for revision in hint.into_iter().chain([adjacent]) {
        if let Some(receipt) = read_exact(revision)?.filter(|receipt| receipt == effect) {
            return Ok(Some(receipt));
        }
    }

    // A later projection update can leave an opaque command ID and its effect
    // current while losing the adjacent revision. Search the immutable applied
    // records only for the full admitted quote and re-read any candidate by
    // its exact revision, which also requires the matching reservation.
    let commands = match open_history_session(data_root, workspace, false)
        .and_then(|session| open_history_dir(&session, "undo-commands-v1", false))
    {
        Ok(commands) => commands,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut latest = None;
    let mut rows = Dir::read_from(&commands)?;
    while let Some(entry) = rows.read() {
        let entry = entry?;
        let Some(name) = entry.file_name().to_str().ok().filter(|name| {
            name.strip_suffix(".applied.json")
                .is_some_and(is_operation_id)
        }) else {
            continue;
        };
        let Ok(Some(mut record)) = read_dir_json(&commands, name) else {
            continue;
        };
        let Some(revision) = record["quote"]["revision"].as_u64().filter(|revision| {
            *revision < adjacent
                && Some(*revision) != hint
                && latest
                    .as_ref()
                    .is_none_or(|(previous, _)| revision > previous)
        }) else {
            continue;
        };
        record["quote"]["revision"] = json!(adjacent);
        if record["quote"] == expected_quote && record["effect"] == *effect {
            if let Some(receipt) = read_exact(revision)?.filter(|receipt| receipt == effect) {
                latest = Some((revision, receipt));
            }
        }
    }
    Ok(latest.map(|(_, receipt)| receipt))
}

async fn apply_single(
    routes: &NativeRoutes,
    principal: &AuthContext,
    owner: i64,
    conversation: &str,
    turn_id: &str,
    turn: &Value,
    operation: &str,
    command: &str,
    revision: u64,
    pending_state: &str,
    target_state: &str,
    redo_of: Option<&str>,
) -> Result<Option<Value>, UndoError> {
    let block = &turn["projection"]["fileChanges"];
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
        let data_dir = routes.data_dir();
        let quote_for_receipt = quote.clone();
        let ref_for_receipt = reference.clone();
        let receipt = crate::spawn_blocking(move || {
            quote_for_receipt.read_settled_receipt(&data_dir, &ref_for_receipt)
        })
        .await
        .map_err(|error| UndoError::Journal(io::Error::other(error)))?
        .map_err(UndoError::Journal)?;
        if let Some(effect) = receipt.filter(|effect| *effect == block["effect"]) {
            return reply(routes, owner, conversation, turn.clone(), effect, true)
                .await
                .map(Some);
        }
    }
    let data_dir = routes.data_dir();
    let opened = crate::spawn_blocking(move || {
        let journal = match UndoJournal::open(&data_dir, quote, &reference) {
            Ok(Some(journal)) => journal,
            Ok(None) => return Ok(None),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(UndoError::Journal(error)),
        };
        let reservation = journal.reservation().map_err(UndoError::Journal)?;
        let applied = journal.applied().map_err(UndoError::Journal)?;
        let has_other_intent = if applied.is_none() && !journal.superseded {
            journal.has_other_intent().map_err(UndoError::Journal)?
        } else {
            false
        };
        Ok(Some((journal, reservation, applied, has_other_intent)))
    })
    .await
    .map_err(|error| UndoError::Journal(io::Error::other(error)))??;
    let Some((journal, reservation, applied, has_other_intent)) = opened else {
        return Ok(None);
    };
    let resuming = reservation.is_some();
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
    if applied.is_none() && (journal.superseded || has_other_intent) {
        return Err(UndoError::Changed);
    }
    let pending_revision = revision.checked_add(1).ok_or(UndoError::Stale)?;
    let (journal, pending) = if resuming
        && matches_state(turn, &journal.quote, pending_state)
        && turn["projectionRevision"] == pending_revision
        && reservation.as_ref() == Some(&turn["projection"]["fileChanges"])
    {
        (journal, turn.clone())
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
        let mut projection = plan["pendingProjection"].clone();
        projection["fileChanges"]["undoAvailable"] = json!(false);
        let mut effect = json!({
            "resumeRequest": {"commandId":command,"expectedProjectionRevision":revision},
        });
        if let Some(source) = redo_of {
            effect["undoReceipt"] = json!(source);
        }
        projection["fileChanges"]["effect"] = effect;
        let expected = projection["fileChanges"].clone();
        let expected_for_reserve = expected.clone();
        let (journal, check_and_reserve) = crate::spawn_blocking(move || {
            let relative = journal.quote.path.as_str();
            let root = Path::new(&journal.quote.workspace);
            let root_identity = journal.quote.root_identity;
            let outcome = with_scope(root, relative, root_identity, |fs| read_image(fs, relative))
                .and_then(|(current, _)| {
                    if !journal.current_matches(&current) {
                        return Err(UndoError::Changed);
                    }
                    journal
                        .reserve(&expected_for_reserve)
                        .map_err(UndoError::Journal)
                });
            (journal, outcome)
        })
        .await
        .map_err(|error| UndoError::Journal(io::Error::other(error)))?;
        check_and_reserve?;
        let result = update_projection(
            routes,
            owner,
            &journal.quote.conversation,
            &journal.quote.turn,
            journal.quote.redo_of.is_some(),
            &journal.operation,
            revision,
            &projection,
            "prepare",
        )
        .await;
        let pending = refresh_turn(
            routes,
            owner,
            &journal.quote.conversation,
            &journal.quote.turn,
        )
        .await?;
        if pending["projectionRevision"] != pending_revision
            || pending["projection"]["fileChanges"] != expected
            || pending["currentAttemptId"] != journal.quote.attempt
        {
            return Err(result
                .err()
                .map(UndoError::Storage)
                .unwrap_or(UndoError::Stale));
        }
        (journal, pending)
    };

    // Match the full server-approved block after the current Attempt and revision
    // are re-read. The path lock also fences intervening managed writes.
    let fresh = refresh_turn(
        routes,
        owner,
        &journal.quote.conversation,
        &journal.quote.turn,
    )
    .await?;
    if fresh["projectionRevision"] != pending_revision
        || fresh["status"] != "completed"
        || !matches_state(&fresh, &journal.quote, pending_state)
        || fresh["projection"]["fileChanges"] != pending["projection"]["fileChanges"]
    {
        return Err(UndoError::Stale);
    }

    let (journal, effect) = if let Some(effect) = applied {
        (journal, effect)
    } else {
        let (journal, restored) = crate::spawn_blocking(move || {
            let relative = journal.quote.path.as_str();
            let root = Path::new(&journal.quote.workspace);
            let root_identity = journal.quote.root_identity;
            let outcome = with_scope(root, relative, root_identity, |fs| restore(fs, &journal));
            (journal, outcome)
        })
        .await
        .map_err(|error| UndoError::Journal(io::Error::other(error)))?;
        (journal, restored?)
    };
    let fresh_obj = fresh.as_object().ok_or(UndoError::Stale)?;
    let mut projection =
        merge_file_changes_settlement(fresh_obj, command, target_state, Some(&effect), None)
            .map_err(|_| UndoError::Stale)?;
    if let Some(block) = projection.get_mut("fileChanges") {
        block["undoAvailable"] = json!(effect["undoReceipt"].is_string());
    }
    let result = update_projection(
        routes,
        owner,
        &journal.quote.conversation,
        &journal.quote.turn,
        journal.quote.redo_of.is_some(),
        &journal.operation,
        pending_revision,
        &Value::Object(projection),
        "settle",
    )
    .await;
    let settled = refresh_turn(
        routes,
        owner,
        &journal.quote.conversation,
        &journal.quote.turn,
    )
    .await?;
    if !matches_state(&settled, &journal.quote, target_state)
        || settled["projectionRevision"].as_u64() != pending_revision.checked_add(1)
        || settled["projection"]["fileChanges"]["effect"] != effect
    {
        return Err(result
            .err()
            .map(UndoError::Storage)
            .unwrap_or(UndoError::Stale));
    }
    drop(journal);
    routes.notify_conv_changed(owner, conversation, None, false);
    reply(routes, owner, conversation, settled, effect, resuming)
        .await
        .map(Some)
}

async fn apply_multi(
    routes: &NativeRoutes,
    principal: &AuthContext,
    owner: i64,
    conversation: &str,
    turn_id: &str,
    turn: &Value,
    operation: &str,
    command: &str,
    revision: u64,
    pending_state: &str,
    target_state: &str,
    redo_of: Option<&str>,
) -> Result<Option<Value>, UndoError> {
    let block = &turn["projection"]["fileChanges"];
    let Some((quote, references)) = prove_multi_quote(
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
    if matches_multi_state(turn, &quote, target_state) {
        let data_dir = routes.data_dir();
        let quote_for_receipt = quote.clone();
        let refs_for_receipt = references.clone();
        let receipt = crate::spawn_blocking(move || {
            quote_for_receipt.read_settled_receipt(&data_dir, &refs_for_receipt)
        })
        .await
        .map_err(|error| UndoError::Journal(io::Error::other(error)))?
        .map_err(UndoError::Journal)?;
        if let Some(effect) = receipt.filter(|effect| *effect == block["effect"]) {
            return reply(routes, owner, conversation, turn.clone(), effect, true)
                .await
                .map(Some);
        }
    }

    let data_dir = routes.data_dir();
    let opened = crate::spawn_blocking(move || {
        let journal = match MultiUndoJournal::open(&data_dir, quote, &references) {
            Ok(Some(journal)) => journal,
            Ok(None) => return Ok(None),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(UndoError::Journal(error)),
        };
        let reservation = journal.reservation().map_err(UndoError::Journal)?;
        let applied = journal.applied().map_err(UndoError::Journal)?;
        let has_other_intent = if applied.is_none() && !journal.superseded {
            journal.has_other_intent().map_err(UndoError::Journal)?
        } else {
            false
        };
        Ok(Some((journal, reservation, applied, has_other_intent)))
    })
    .await
    .map_err(|error| UndoError::Journal(io::Error::other(error)))??;
    let Some((journal, reservation, applied, has_other_intent)) = opened else {
        return Ok(None);
    };

    let resuming = reservation.is_some();
    if applied.is_some() && !resuming {
        return Err(UndoError::Changed);
    }
    if resuming
        && matches_multi_state(turn, &journal.quote, target_state)
        && turn["projection"]["fileChanges"]["effect"] == json!(applied)
    {
        let Some(effect) = applied else {
            return Err(UndoError::Changed);
        };
        return reply(routes, owner, conversation, turn.clone(), effect, true)
            .await
            .map(Some);
    }
    if applied.is_none() && (journal.superseded || has_other_intent) {
        return Err(UndoError::Changed);
    }

    let pending_revision = revision.checked_add(1).ok_or(UndoError::Stale)?;
    let (journal, pending) = if resuming
        && matches_multi_state(turn, &journal.quote, pending_state)
        && turn["projectionRevision"] == pending_revision
        && reservation.as_ref() == Some(&turn["projection"]["fileChanges"])
    {
        (journal, turn.clone())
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
        let mut projection = plan["pendingProjection"].clone();
        projection["fileChanges"]["undoAvailable"] = json!(false);
        let mut effect = json!({
            "resumeRequest": {"commandId":command,"expectedProjectionRevision":revision},
        });
        if let Some(source) = redo_of {
            effect["undoReceipt"] = json!(source);
        }
        projection["fileChanges"]["effect"] = effect;
        let expected = projection["fileChanges"].clone();
        let expected_for_reserve = expected.clone();
        let (journal, preflight_and_reserve) = crate::spawn_blocking(move || {
            let outcome = journal.verify_all_current_on_disk().and_then(|()| {
                journal
                    .reserve(&expected_for_reserve)
                    .map_err(UndoError::Journal)
            });
            (journal, outcome)
        })
        .await
        .map_err(|error| UndoError::Journal(io::Error::other(error)))?;
        preflight_and_reserve?;
        let result = update_projection(
            routes,
            owner,
            &journal.quote.conversation,
            &journal.quote.turn,
            journal.quote.redo_of.is_some(),
            &journal.operation,
            revision,
            &projection,
            "prepare",
        )
        .await;
        let pending = refresh_turn(
            routes,
            owner,
            &journal.quote.conversation,
            &journal.quote.turn,
        )
        .await?;
        if pending["projectionRevision"] != pending_revision
            || pending["projection"]["fileChanges"] != expected
            || pending["currentAttemptId"] != journal.quote.attempt
        {
            return Err(result
                .err()
                .map(UndoError::Storage)
                .unwrap_or(UndoError::Stale));
        }
        (journal, pending)
    };

    // Match the full server-approved block after the current Attempt and revision
    // are re-read. All per-path locks fence intervening managed writes.
    let fresh = refresh_turn(
        routes,
        owner,
        &journal.quote.conversation,
        &journal.quote.turn,
    )
    .await?;
    if fresh["projectionRevision"] != pending_revision
        || fresh["status"] != "completed"
        || !matches_multi_state(&fresh, &journal.quote, pending_state)
        || fresh["projection"]["fileChanges"] != pending["projection"]["fileChanges"]
    {
        return Err(UndoError::Stale);
    }

    let (journal, effect) = if let Some(effect) = applied {
        (journal, effect)
    } else {
        let (journal, restored) = crate::spawn_blocking(move || {
            let outcome = journal.restore_all_and_record_applied();
            (journal, outcome)
        })
        .await
        .map_err(|error| UndoError::Journal(io::Error::other(error)))?;
        (journal, restored?)
    };
    let fresh_obj = fresh.as_object().ok_or(UndoError::Stale)?;
    let mut projection =
        merge_file_changes_settlement(fresh_obj, command, target_state, Some(&effect), None)
            .map_err(|_| UndoError::Stale)?;
    if let Some(block) = projection.get_mut("fileChanges") {
        block["undoAvailable"] = json!(effect["undoReceipt"].is_string());
    }
    let result = update_projection(
        routes,
        owner,
        &journal.quote.conversation,
        &journal.quote.turn,
        journal.quote.redo_of.is_some(),
        &journal.operation,
        pending_revision,
        &Value::Object(projection),
        "settle",
    )
    .await;
    let settled = refresh_turn(
        routes,
        owner,
        &journal.quote.conversation,
        &journal.quote.turn,
    )
    .await?;
    if !matches_multi_state(&settled, &journal.quote, target_state)
        || settled["projectionRevision"].as_u64() != pending_revision.checked_add(1)
        || settled["projection"]["fileChanges"]["effect"] != effect
    {
        return Err(result
            .err()
            .map(UndoError::Storage)
            .unwrap_or(UndoError::Stale));
    }
    drop(journal);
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
    let Some(files) = block["files"].as_array() else {
        return;
    };
    if uses_single_replacement_journal(files) {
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
        let data_dir = routes.data_dir();
        let quote_for_read = quote.clone();
        let Ok(Ok(Some(reservation))) = crate::spawn_blocking(move || {
            quote_for_read.read_pending_reservation(&data_dir, &reference)
        })
        .await
        else {
            return;
        };
        if reservation != *block {
            return;
        }
        turn["projection"]["fileChanges"]["effect"]["resumeRequest"] =
            json!({"commandId":quote.command,"expectedProjectionRevision":quote.revision});
    } else if !files.is_empty() {
        let Ok(Some((quote, references))) = prove_multi_quote(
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
        let data_dir = routes.data_dir();
        let quote_for_read = quote.clone();
        let Ok(Ok(Some(reservation))) = crate::spawn_blocking(move || {
            quote_for_read.read_pending_reservation(&data_dir, &references)
        })
        .await
        else {
            return;
        };
        if reservation != *block {
            return;
        }
        turn["projection"]["fileChanges"]["effect"]["resumeRequest"] =
            json!({"commandId":quote.command,"expectedProjectionRevision":quote.revision});
    }
}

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
        || wi_validate_relative_path(&json!(relative)).is_err()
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

async fn prove_multi_quote(
    routes: &NativeRoutes,
    principal: &AuthContext,
    owner: i64,
    conversation: &str,
    turn_id: &str,
    turn: &Value,
    command: &str,
    revision: u64,
    redo_of: Option<&str>,
) -> Result<Option<(BatchUndoQuote, HashMap<String, Value>)>, UndoError> {
    let block = &turn["projection"]["fileChanges"];
    let Some(files) = block["files"]
        .as_array()
        .filter(|files| !files.is_empty() && !uses_single_replacement_journal(files))
    else {
        return Ok(None);
    };
    let (Some(attempt), Some(task)) = (turn["currentAttemptId"].as_str(), block["taskId"].as_str())
    else {
        return Ok(None);
    };
    if turn["status"] != "completed"
        || block["truncated"] == true
        || task != format!("conversation-attempt:{attempt}")
    {
        return Ok(None);
    }

    let mut workspace: Option<&str> = None;
    let mut seen_paths: HashSet<&str> = HashSet::with_capacity(files.len());
    let mut expected_by_write_id: HashMap<String, String> = HashMap::with_capacity(files.len());
    for file in files {
        let (Some(relative), Some(root_path), Some(write_id)) = (
            file["path"].as_str(),
            file["rootPath"].as_str(),
            file["changeId"].as_str(),
        ) else {
            return Ok(None);
        };
        if wi_validate_relative_path(&json!(relative)).is_err() || !is_operation_id(write_id) {
            return Ok(None);
        }
        match workspace {
            None => workspace = Some(root_path),
            Some(existing) if existing == root_path => {}
            Some(_) => return Ok(None),
        }
        if !seen_paths.insert(relative) {
            return Ok(None);
        }
        if expected_by_write_id
            .insert(write_id.to_owned(), relative.to_owned())
            .is_some()
        {
            return Ok(None);
        }
    }
    let Some(workspace) = workspace else {
        return Ok(None);
    };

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
    }
    let tenant = match super::turn_submit::attended_tenant(routes, principal, owner) {
        Ok(tenant) => tenant,
        Err(_) => return Ok(None),
    };

    let Some((write_order, references)) =
        proof_all(routes, owner, task, &expected_by_write_id).await?
    else {
        return Ok(None);
    };
    let mut root_identity: Option<[u64; 2]> = None;
    let mut ordered_files = Vec::with_capacity(write_order.len());
    for write_id in write_order {
        let Some(path) = expected_by_write_id.get(&write_id) else {
            return Ok(None);
        };
        let Some(reference) = references.get(&write_id) else {
            return Ok(None);
        };
        let Some(identity) = pair(&reference["rootIdentity"]) else {
            return Ok(None);
        };
        match root_identity {
            None => root_identity = Some(identity),
            Some(existing) if existing == identity => {}
            Some(_) => return Ok(None),
        }
        if reference["kind"] != "project_file_write"
            || reference["changeId"] != write_id
            || reference["path"] != *path
            || reference["basePath"] != workspace
            || reference["taskId"] != task
        {
            return Ok(None);
        }
        ordered_files.push(BatchFileEntry {
            path: path.clone(),
            write_id,
        });
    }
    let Some(root_identity) = root_identity else {
        return Ok(None);
    };
    let quote = BatchUndoQuote {
        owner: owner_id,
        tenant,
        conversation: conversation.into(),
        turn: turn_id.into(),
        attempt: attempt.into(),
        task: task.into(),
        workspace: workspace.into(),
        root_identity,
        files: ordered_files,
        command: command.into(),
        revision,
        redo_of: redo_of.map(str::to_owned),
    };
    Ok(Some((quote, references)))
}

// ── Multi-file journal model & atomic persistence ─────────────────────

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct BatchFileEntry {
    path: String,
    write_id: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct BatchUndoQuote {
    owner: u64,
    tenant: Option<String>,
    conversation: String,
    turn: String,
    attempt: String,
    task: String,
    workspace: String,
    root_identity: [u64; 2],
    /// Forward write order (matches event sequence return order).
    files: Vec<BatchFileEntry>,
    command: String,
    revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    redo_of: Option<String>,
}

impl BatchUndoQuote {
    fn id(&self) -> io::Result<String> {
        let digest = Sha256::digest(serde_json::to_vec(self)?);
        Ok(hex::encode(&digest[..16]))
    }

    fn matches_writes(&self, references: &HashMap<String, Value>) -> bool {
        if self.files.is_empty() || references.len() != self.files.len() {
            return false;
        }
        self.files.iter().all(|entry| {
            let Some(reference) = references.get(&entry.write_id) else {
                return false;
            };
            is_operation_id(&entry.write_id)
                && reference["changeId"] == entry.write_id
                && reference["path"] == entry.path
                && reference["basePath"] == self.workspace
                && reference["rootIdentity"] == json!(self.root_identity)
                && reference["taskId"] == self.task
                && reference["kind"] == "project_file_write"
        })
    }

    fn read_settled_receipt(
        &self,
        data_root: &Path,
        references: &HashMap<String, Value>,
    ) -> io::Result<Option<Value>> {
        let Some(commands) = self.open_retained_commands(data_root, references)? else {
            return Ok(None);
        };
        let operation = self.id()?;
        if self.read_reservation(&commands, &operation)?.is_none() {
            return Ok(None);
        }
        self.read_applied(&commands, &operation)
    }

    fn read_pending_reservation(
        &self,
        data_root: &Path,
        references: &HashMap<String, Value>,
    ) -> io::Result<Option<Value>> {
        let Some(commands) = self.open_retained_commands(data_root, references)? else {
            return Ok(None);
        };
        self.read_reservation(&commands, &self.id()?)
    }

    fn open_retained_commands(
        &self,
        data_root: &Path,
        references: &HashMap<String, Value>,
    ) -> io::Result<Option<File>> {
        if !self.matches_writes(references) {
            return Ok(None);
        }
        let access = open_history_session(data_root, &self.workspace, false)
            .and_then(|session| open_history_dir(&session, "undo-commands-v1", false));
        match access {
            Ok(commands) => Ok(Some(commands)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn read_reservation(&self, commands: &File, operation: &str) -> io::Result<Option<Value>> {
        let Some(record) = read_dir_json(commands, &format!("{operation}.json"))? else {
            return Ok(None);
        };
        if record["quote"] != serde_json::to_value(self)? || !record["pending"].is_object() {
            return Err(invalid_journal());
        }
        Ok(Some(record["pending"].clone()))
    }

    fn read_applied(&self, commands: &File, operation: &str) -> io::Result<Option<Value>> {
        let Some(record) = read_dir_json(commands, &format!("{operation}.applied.json"))? else {
            return Ok(None);
        };
        let retaining_redo = record.get("redoWitnesses").is_some();
        if record["quote"] != serde_json::to_value(self)?
            || record["effect"] != self.effect(operation, retaining_redo)
        {
            return Err(invalid_journal());
        }
        Ok(Some(record["effect"].clone()))
    }

    fn effect(&self, operation: &str, retaining_redo: bool) -> Value {
        if let Some(source) = &self.redo_of {
            let paths: Vec<&str> = self.files.iter().map(|entry| entry.path.as_str()).collect();
            return json!({
                "ok": true,
                "redone": paths.len(),
                "failed": 0,
                "files": paths,
                "undoReceipt": source,
            });
        }
        let paths: Vec<&str> = self
            .files
            .iter()
            .rev()
            .map(|entry| entry.path.as_str())
            .collect();
        let mut effect = json!({
            "ok": true,
            "undone": paths.len(),
            "failed": 0,
            "files": paths,
        });
        if retaining_redo {
            effect["undoReceipt"] = json!(operation);
        }
        effect
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum DiskState {
    Present(Vec<u8>),
    Absent,
}

#[derive(Clone, Debug)]
struct MultiUndoFile {
    path: String,
    write_id: String,
    file_op_id: String,
    expected_current: Option<(String, u64)>,
    target: DiskState,
}

struct OriginalJournalRecord {
    path: String,
    journal_key: String,
    original: DiskState,
    written_digest: String,
    written_bytes: u64,
}

struct MultiUndoJournal {
    quote: BatchUndoQuote,
    operation: String,
    /// Files ordered in execution order (reverse write order for undo; forward for redo).
    files: Vec<MultiUndoFile>,
    source_undo_command: Option<String>,
    superseded: bool,
    _locks: Vec<HistoryLock>,
    commands: File,
    intents: File,
}

impl MultiUndoJournal {
    fn open(
        data_root: &Path,
        quote: BatchUndoQuote,
        references: &HashMap<String, Value>,
    ) -> io::Result<Option<Self>> {
        for entry in &quote.files {
            wi_validate_relative_path(&json!(entry.path)).map_err(io::Error::other)?;
        }
        if !quote.matches_writes(references) {
            return Ok(None);
        }
        let session = open_history_session(data_root, &quote.workspace, false)?;
        let locks_dir = open_history_dir(&session, "file-locks", false)?;
        let mut sorted_paths: Vec<&str> = quote.files.iter().map(|f| f.path.as_str()).collect();
        sorted_paths.sort_unstable();
        let mut locks = Vec::with_capacity(sorted_paths.len());
        for path in sorted_paths {
            locks.push(HistoryLock::try_existing(&locks_dir, path)?);
        }
        let records = open_history_dir(&session, "records", false)?;
        let intents = open_history_dir(&session, "write-intents-v1", false)?;

        let entry_by_write_id: HashMap<&str, &BatchFileEntry> = quote
            .files
            .iter()
            .map(|entry| (entry.write_id.as_str(), entry))
            .collect();
        let target_paths: HashSet<&str> = quote.files.iter().map(|f| f.path.as_str()).collect();

        let mut latest_key_by_path: HashMap<String, String> = HashMap::new();
        let mut originals: HashMap<String, OriginalJournalRecord> =
            HashMap::with_capacity(quote.files.len());
        let mut rows = Dir::read_from(&records)?;
        while let Some(entry) = rows.read() {
            let entry = entry?;
            let Some(name) = entry
                .file_name()
                .to_str()
                .ok()
                .filter(|name| name.ends_with(".json"))
            else {
                continue;
            };
            let Some(record) = read_dir_json(&records, name)? else {
                continue;
            };
            if record["basePath"] == quote.workspace {
                if let Some(rec_path) = record["path"].as_str().filter(|p| target_paths.contains(p))
                {
                    let key = record["journalKey"].as_str().ok_or_else(invalid_journal)?;
                    match latest_key_by_path.get_mut(rec_path) {
                        Some(current) => {
                            if key > current.as_str() {
                                *current = key.to_owned();
                            }
                        }
                        None => {
                            latest_key_by_path.insert(rec_path.to_owned(), key.to_owned());
                        }
                    }
                }
            }
            if record["taskId"] != quote.task || record["convId"] != quote.conversation {
                continue;
            }
            let Some(write_id) = record["changeId"].as_str() else {
                return Ok(None);
            };
            let Some(expected_entry) = entry_by_write_id.get(write_id) else {
                return Ok(None);
            };
            let Some(reference) = references.get(write_id) else {
                return Ok(None);
            };
            if originals.contains_key(write_id)
                || record["type"] != "write_file"
                || (quote.files.len() == 1
                    && (record["action"] != "created" || record["existed"] != false))
                || record["path"] != expected_entry.path
                || record["basePath"] != quote.workspace
                || record["postImage"]["kind"] != "content"
                || record["postImage"]["root"] != reference["rootIdentity"]
                || record["postImage"]["digest"] != reference["postDigest"]
                || record["postImage"]["bytes"] != reference["postBytes"]
            {
                return Ok(None);
            }
            let written_bytes = reference["postBytes"]
                .as_u64()
                .ok_or_else(invalid_journal)?;
            let written_digest = reference["postDigest"]
                .as_str()
                .ok_or_else(invalid_journal)?
                .to_owned();
            if written_bytes > MAX_IMAGE_BYTES as u64 {
                return Ok(None);
            }
            let original_state = if record["existed"] == true {
                if record["originalContentB64"] != true {
                    return Ok(None);
                }
                let encoded = record["originalContent"]
                    .as_str()
                    .ok_or_else(invalid_journal)?;
                let preimage = STANDARD.decode(encoded).map_err(io::Error::other)?;
                if preimage.len() > MAX_IMAGE_BYTES {
                    return Ok(None);
                }
                DiskState::Present(preimage)
            } else if record["existed"] == false {
                if !record["originalContent"].is_null() || record["originalContentB64"] != false {
                    return Ok(None);
                }
                DiskState::Absent
            } else {
                return Ok(None);
            };
            let journal_key = record["journalKey"]
                .as_str()
                .ok_or_else(invalid_journal)?
                .to_owned();
            originals.insert(
                write_id.to_owned(),
                OriginalJournalRecord {
                    path: expected_entry.path.clone(),
                    journal_key,
                    original: original_state,
                    written_digest,
                    written_bytes,
                },
            );
        }
        if originals.len() != quote.files.len() {
            return Ok(None);
        }
        let superseded = originals.values().any(|rec| {
            latest_key_by_path.get(&rec.path).map(String::as_str) != Some(rec.journal_key.as_str())
        });

        let operation = quote.id()?;
        let commands = open_history_dir(&session, "undo-commands-v1", true)?;
        let (files, source_undo_command) = if let Some(redo_of) = quote.redo_of.as_deref() {
            let Some((source_command, redo_images)) =
                batch_redo_witnesses(&commands, &quote, redo_of, &originals)?
            else {
                return Ok(None);
            };
            let mut planned = Vec::with_capacity(quote.files.len());
            for entry in &quote.files {
                let Some(orig) = originals.remove(&entry.write_id) else {
                    return Ok(None);
                };
                let Some(post_bytes) = redo_images.get(&entry.write_id) else {
                    return Ok(None);
                };
                let expected_current = match &orig.original {
                    DiskState::Present(preimage) => {
                        Some((blake2b_256_hex(preimage), preimage.len() as u64))
                    }
                    DiskState::Absent => None,
                };
                planned.push(MultiUndoFile {
                    path: entry.path.clone(),
                    write_id: entry.write_id.clone(),
                    file_op_id: derive_file_op_id(&operation, &entry.write_id),
                    expected_current,
                    target: DiskState::Present(post_bytes.clone()),
                });
            }
            (planned, Some(source_command))
        } else {
            let mut planned = Vec::with_capacity(quote.files.len());
            for entry in quote.files.iter().rev() {
                let Some(orig) = originals.remove(&entry.write_id) else {
                    return Ok(None);
                };
                planned.push(MultiUndoFile {
                    path: entry.path.clone(),
                    write_id: entry.write_id.clone(),
                    file_op_id: derive_file_op_id(&operation, &entry.write_id),
                    expected_current: Some((orig.written_digest, orig.written_bytes)),
                    target: orig.original,
                });
            }
            (planned, None)
        };

        Ok(Some(Self {
            quote,
            operation,
            files,
            source_undo_command,
            superseded,
            _locks: locks,
            commands,
            intents,
        }))
    }

    fn reservation(&self) -> io::Result<Option<Value>> {
        self.quote.read_reservation(&self.commands, &self.operation)
    }

    fn reserve(&self, pending: &Value) -> io::Result<()> {
        if let Some(saved) = self.reservation()? {
            return if saved == *pending {
                Ok(())
            } else {
                Err(invalid_journal())
            };
        }
        let name = format!("{}.json", self.operation);
        publish_dir_json(
            &self.commands,
            &name,
            &self.operation,
            &json!({"quote": self.quote, "pending": pending}),
        )
    }

    fn applied(&self) -> io::Result<Option<Value>> {
        let effect = self.quote.read_applied(&self.commands, &self.operation)?;
        if effect.is_some() {
            self.cleanup_transient_files()?;
        }
        Ok(effect)
    }

    fn has_other_intent(&self) -> io::Result<bool> {
        let own_intents: HashSet<String> = self
            .files
            .iter()
            .map(|f| format!("{}.json", f.file_op_id))
            .collect();
        let own_paths: HashSet<&str> = self.files.iter().map(|f| f.path.as_str()).collect();
        let mut rows = Dir::read_from(&self.intents)?;
        while let Some(entry) = rows.read() {
            let entry = entry?;
            let Some(name) = entry
                .file_name()
                .to_str()
                .ok()
                .filter(|name| name.ends_with(".json") && !own_intents.contains(*name))
            else {
                continue;
            };
            if read_dir_json(&self.intents, name)?.is_some_and(|intent| {
                intent["path"]
                    .as_str()
                    .is_some_and(|path| own_paths.contains(path))
            }) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn verify_all_current_on_disk(&self) -> Result<(), UndoError> {
        let root = Path::new(&self.quote.workspace);
        let root_identity = self.quote.root_identity;
        for file in &self.files {
            with_scope(root, &file.path, root_identity, |fs| {
                match &file.expected_current {
                    Some((expected_digest, expected_bytes)) => {
                        let (current, _) = read_image(fs, &file.path)?;
                        if !bytes_match(&current, expected_digest, *expected_bytes) {
                            return Err(UndoError::Changed);
                        }
                    }
                    None => {
                        let existing = fs
                            .read_write_preimage_bounded(&file.path, MAX_IMAGE_BYTES)
                            .map_err(|_| UndoError::Changed)?;
                        if existing.is_some() {
                            return Err(UndoError::Changed);
                        }
                    }
                }
                Ok(())
            })?;
        }
        Ok(())
    }

    fn finish_create(
        &self,
        file: &MultiUndoFile,
        result: io::Result<String>,
    ) -> Result<(), UndoError> {
        match result {
            Ok(_) => Ok(()),
            Err(error)
                if error
                    .get_ref()
                    .is_some_and(|cause| cause.is::<FileCreationConflict>()) =>
            {
                // The kernel refused publication and the stage was discarded.
                // Keep the pending command and allow it to stage again.
                self.clear_file_intent(file).map_err(UndoError::Journal)?;
                Err(UndoError::Changed)
            }
            Err(error) => Err(UndoError::Journal(error)),
        }
    }

    fn file_intent(&self, file: &MultiUndoFile) -> io::Result<Option<Value>> {
        let name = format!("{}.json", file.file_op_id);
        let Some(record) = read_dir_json(&self.intents, &name)? else {
            return Ok(None);
        };
        wi_validate_record(&record).map_err(io::Error::other)?;
        let DiskState::Present(replacement) = &file.target else {
            return Err(invalid_journal());
        };
        if record["changeId"] != file.file_op_id
            || record["state"] != "prepared"
            || record["stageName"] != format!(".tofu_atomic_{}", file.file_op_id)
            || record["basePath"] != self.quote.workspace
            || record["rootPath"] != self.quote.workspace
            || record["path"] != file.path
            || record["rootIdentity"] != json!(self.quote.root_identity)
            || record["convId"] != self.quote.conversation
            || record["taskId"] != self.quote.task
            || record["postDigest"] != blake2b_256_hex(replacement)
            || record["postBytes"] != replacement.len()
        {
            return Err(invalid_journal());
        }
        Ok(Some(record))
    }

    fn prepare_file_intent(
        &self,
        file: &MultiUndoFile,
        previous: Option<&[u8]>,
        stage: &str,
        staged_identity: [u64; 2],
    ) -> io::Result<()> {
        if self.reservation()?.is_none() {
            return Err(invalid_journal());
        }
        match (&file.expected_current, previous) {
            (Some((digest, bytes)), Some(prev)) if bytes_match(prev, digest, *bytes) => {}
            (None, None) => {}
            _ => return Err(invalid_journal()),
        }
        let DiskState::Present(replacement) = &file.target else {
            return Err(invalid_journal());
        };
        let intent = json!({
            "version": 1,
            "state": "prepared",
            "changeId": file.file_op_id,
            "basePath": self.quote.workspace,
            "rootPath": self.quote.workspace,
            "path": file.path,
            "stageName": stage,
            "rootIdentity": self.quote.root_identity,
            "stagedIdentity": staged_identity,
            "original": previous.map(|bytes| STANDARD.encode(bytes)),
            "postBytes": replacement.len(),
            "postDigest": blake2b_256_hex(replacement),
            "convId": self.quote.conversation,
            "taskId": self.quote.task,
        });
        wi_validate_record(&intent).map_err(io::Error::other)?;
        let name = format!("{}.json", file.file_op_id);
        publish_dir_json(&self.intents, &name, &file.file_op_id, &intent)
    }

    fn clear_file_intent(&self, file: &MultiUndoFile) -> io::Result<()> {
        let name = format!("{}.json", file.file_op_id);
        match unlinkat(&self.intents, name.as_str(), AtFlags::empty()) {
            Ok(()) => self.intents.sync_all(),
            Err(Errno::NOENT) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    fn persist_redo_image(&self, file: &MultiUndoFile, current: &[u8]) -> io::Result<()> {
        let Some((expected_digest, expected_bytes)) = &file.expected_current else {
            return Err(invalid_journal());
        };
        if !bytes_match(current, expected_digest, *expected_bytes) {
            return Err(invalid_journal());
        }
        let name = redo_image_name(&file.write_id);
        let witness = json!({
            "writeId": file.write_id,
            "content": STANDARD.encode(current),
        });
        match read_dir_json(&self.commands, &name)? {
            Some(old) if old == witness => Ok(()),
            Some(_) => Err(invalid_journal()),
            None => publish_dir_json(
                &self.commands,
                &name,
                &format!("{}-{}", self.operation, file.write_id),
                &witness,
            ),
        }
    }

    fn step_marker_name(&self, file: &MultiUndoFile) -> String {
        format!("{}.step.{}.json", self.operation, file.write_id)
    }

    fn unlink_marker_name(&self, file: &MultiUndoFile) -> String {
        format!("{}.unlink.{}.json", self.operation, file.write_id)
    }

    fn step_is_done(&self, file: &MultiUndoFile) -> io::Result<bool> {
        let name = self.step_marker_name(file);
        let Some(marker) = read_dir_json(&self.commands, &name)? else {
            return Ok(false);
        };
        if marker["operation"] != self.operation
            || marker["writeId"] != file.write_id
            || marker["path"] != file.path
        {
            return Err(invalid_journal());
        }
        Ok(true)
    }

    fn mark_step_done(&self, file: &MultiUndoFile) -> io::Result<()> {
        if self.step_is_done(file)? {
            return Ok(());
        }
        let name = self.step_marker_name(file);
        publish_dir_json(
            &self.commands,
            &name,
            &format!("step-{}", file.file_op_id),
            &json!({
                "operation": self.operation,
                "writeId": file.write_id,
                "path": file.path,
            }),
        )
    }

    fn read_unlink_marker(&self, file: &MultiUndoFile) -> io::Result<Option<[u64; 2]>> {
        let name = self.unlink_marker_name(file);
        let Some(marker) = read_dir_json(&self.commands, &name)? else {
            return Ok(None);
        };
        if marker["operation"] != self.operation
            || marker["writeId"] != file.write_id
            || marker["path"] != file.path
        {
            return Err(invalid_journal());
        }
        pair(&marker["targetIdentity"])
            .ok_or_else(invalid_journal)
            .map(Some)
    }

    fn write_unlink_marker(
        &self,
        file: &MultiUndoFile,
        target_identity: [u64; 2],
    ) -> io::Result<()> {
        if let Some(saved) = self.read_unlink_marker(file)? {
            return if saved == target_identity {
                Ok(())
            } else {
                Err(invalid_journal())
            };
        }
        let name = self.unlink_marker_name(file);
        publish_dir_json(
            &self.commands,
            &name,
            &format!("unlink-{}", file.file_op_id),
            &json!({
                "operation": self.operation,
                "writeId": file.write_id,
                "path": file.path,
                "targetIdentity": target_identity,
            }),
        )
    }

    fn clear_unlink_marker(&self, file: &MultiUndoFile) -> io::Result<()> {
        let name = self.unlink_marker_name(file);
        match unlinkat(&self.commands, name.as_str(), AtFlags::empty()) {
            Ok(()) => self.commands.sync_all(),
            Err(Errno::NOENT) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    fn cleanup_transient_files(&self) -> io::Result<()> {
        let mut intents_changed = false;
        let mut commands_changed = false;
        for file in &self.files {
            let intent_name = format!("{}.json", file.file_op_id);
            match unlinkat(&self.intents, intent_name.as_str(), AtFlags::empty()) {
                Ok(()) => intents_changed = true,
                Err(Errno::NOENT) => {}
                Err(error) => return Err(error.into()),
            }
            for marker_name in [self.step_marker_name(file), self.unlink_marker_name(file)] {
                match unlinkat(&self.commands, marker_name.as_str(), AtFlags::empty()) {
                    Ok(()) => commands_changed = true,
                    Err(Errno::NOENT) => {}
                    Err(error) => return Err(error.into()),
                }
            }
        }
        if intents_changed {
            self.intents.sync_all()?;
        }
        if commands_changed {
            self.commands.sync_all()?;
        }
        Ok(())
    }

    fn restore_all_and_record_applied(&self) -> Result<Value, UndoError> {
        if let Some(effect) = self.applied().map_err(UndoError::Journal)? {
            return Ok(effect);
        }
        let root = Path::new(&self.quote.workspace);
        let root_identity = self.quote.root_identity;
        let retaining_redo = self.quote.redo_of.is_none();

        for file in &self.files {
            if self.step_is_done(file).map_err(UndoError::Journal)? {
                self.clear_file_intent(file).map_err(UndoError::Journal)?;
                self.clear_unlink_marker(file).map_err(UndoError::Journal)?;
                continue;
            }
            let stage = format!(".tofu_atomic_{}", file.file_op_id);
            match (&file.expected_current, &file.target) {
                (Some((exp_digest, exp_bytes)), DiskState::Present(replacement)) => {
                    if let Some(intent) = self.file_intent(file).map_err(UndoError::Journal)? {
                        let staged = pair(&intent["stagedIdentity"]).ok_or(UndoError::Changed)?;
                        with_scope(root, &file.path, root_identity, |fs| {
                            let (current, identity) = read_image(fs, &file.path)?;
                            if identity == staged && current == *replacement {
                                fs.sync_file_parent(&file.path, root_identity)
                                    .map_err(UndoError::Journal)?;
                            } else {
                                if !bytes_match(&current, exp_digest, *exp_bytes) {
                                    return Err(UndoError::Changed);
                                }
                                fs.resume_journaled_file(
                                    &file.path,
                                    &current,
                                    replacement,
                                    root_identity,
                                    &stage,
                                    staged,
                                )
                                .map_err(UndoError::Journal)?;
                            }
                            Ok(())
                        })?;
                        if retaining_redo {
                            let encoded = intent["original"]
                                .as_str()
                                .ok_or_else(|| UndoError::Journal(invalid_journal()))?;
                            let original_bytes = STANDARD
                                .decode(encoded)
                                .map_err(|error| UndoError::Journal(io::Error::other(error)))?;
                            self.persist_redo_image(file, &original_bytes)
                                .map_err(UndoError::Journal)?;
                        }
                    } else {
                        with_scope(root, &file.path, root_identity, |fs| {
                            let (current, _) = read_image(fs, &file.path)?;
                            if !bytes_match(&current, exp_digest, *exp_bytes) {
                                return Err(UndoError::Changed);
                            }
                            if retaining_redo {
                                self.persist_redo_image(file, &current)
                                    .map_err(UndoError::Journal)?;
                            }
                            fs.replace_journaled_file(
                                &file.path,
                                &current,
                                replacement,
                                root_identity,
                                &stage,
                                &mut |identity| {
                                    self.prepare_file_intent(file, Some(&current), &stage, identity)
                                },
                            )
                            .map_err(UndoError::Journal)?;
                            Ok(())
                        })?;
                    }
                    self.mark_step_done(file).map_err(UndoError::Journal)?;
                    self.clear_file_intent(file).map_err(UndoError::Journal)?;
                }
                (None, DiskState::Present(replacement)) => {
                    if let Some(intent) = self.file_intent(file).map_err(UndoError::Journal)? {
                        let staged = pair(&intent["stagedIdentity"]).ok_or(UndoError::Changed)?;
                        resume_created_file(
                            root,
                            &file.path,
                            root_identity,
                            &stage,
                            staged,
                            replacement,
                        )?;
                    } else {
                        with_scope(root, &file.path, root_identity, |fs| {
                            let existing = fs
                                .read_write_preimage_bounded(&file.path, MAX_IMAGE_BYTES)
                                .map_err(|_| UndoError::Changed)?;
                            if existing.is_some() {
                                return Err(UndoError::Changed);
                            }
                            let result = fs.create_journaled_file(
                                &file.path,
                                replacement,
                                root_identity,
                                &stage,
                                &mut |identity| {
                                    self.prepare_file_intent(file, None, &stage, identity)
                                },
                            );
                            self.finish_create(file, result)
                        })?;
                    }
                    self.mark_step_done(file).map_err(UndoError::Journal)?;
                    self.clear_file_intent(file).map_err(UndoError::Journal)?;
                }
                (Some((exp_digest, exp_bytes)), DiskState::Absent) => {
                    let pending_unlink =
                        self.read_unlink_marker(file).map_err(UndoError::Journal)?;
                    let current_opt = with_scope(root, &file.path, root_identity, |fs| {
                        match fs.read_edit_preimage_and_identity(&file.path, MAX_IMAGE_BYTES) {
                            Ok(found) => Ok(Some(found)),
                            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
                            Err(_) => Err(UndoError::Changed),
                        }
                    })?;
                    match (pending_unlink, current_opt) {
                        (Some(_), None) => {
                            sync_parent_dir(root, &file.path, root_identity)?;
                        }
                        (Some(expected_id), Some((current, identity))) => {
                            if identity != expected_id
                                || !bytes_match(&current, exp_digest, *exp_bytes)
                            {
                                return Err(UndoError::Changed);
                            }
                            if retaining_redo {
                                self.persist_redo_image(file, &current)
                                    .map_err(UndoError::Journal)?;
                            }
                            unlink_verified_file(
                                root,
                                &file.path,
                                root_identity,
                                exp_digest,
                                *exp_bytes,
                                identity,
                            )?;
                        }
                        (None, Some((current, identity))) => {
                            if !bytes_match(&current, exp_digest, *exp_bytes) {
                                return Err(UndoError::Changed);
                            }
                            if retaining_redo {
                                self.persist_redo_image(file, &current)
                                    .map_err(UndoError::Journal)?;
                            }
                            self.write_unlink_marker(file, identity)
                                .map_err(UndoError::Journal)?;
                            unlink_verified_file(
                                root,
                                &file.path,
                                root_identity,
                                exp_digest,
                                *exp_bytes,
                                identity,
                            )?;
                        }
                        (None, None) => return Err(UndoError::Changed),
                    }
                    self.mark_step_done(file).map_err(UndoError::Journal)?;
                    self.clear_unlink_marker(file).map_err(UndoError::Journal)?;
                }
                (None, DiskState::Absent) => return Err(UndoError::Changed),
            }
        }

        self.record_applied().map_err(UndoError::Journal)
    }

    fn record_applied(&self) -> io::Result<Value> {
        if let Some(effect) = self.applied()? {
            return Ok(effect);
        }
        if self.reservation()?.is_none() {
            return Err(invalid_journal());
        }
        let retaining_redo = self.quote.redo_of.is_none();
        let effect = self.quote.effect(&self.operation, retaining_redo);
        let mut record = json!({
            "quote": self.quote,
            "effect": effect,
        });
        if retaining_redo {
            let mut witnesses = Vec::with_capacity(self.quote.files.len());
            for entry in &self.quote.files {
                let name = redo_image_name(&entry.write_id);
                let Some(witness) = read_dir_json(&self.commands, &name)? else {
                    return Err(invalid_journal());
                };
                if witness["writeId"] != entry.write_id || !witness["content"].is_string() {
                    return Err(invalid_journal());
                }
                witnesses.push(entry.write_id.clone());
            }
            record["redoWitnesses"] = json!(witnesses);
        }
        let name = format!("{}.applied.json", self.operation);
        publish_dir_json(&self.commands, &name, &self.operation, &record)?;
        self.cleanup_transient_files()?;
        Ok(effect)
    }
}

fn batch_redo_witnesses(
    commands: &File,
    quote: &BatchUndoQuote,
    source: &str,
    originals: &HashMap<String, OriginalJournalRecord>,
) -> io::Result<Option<(String, HashMap<String, Vec<u8>>)>> {
    if !is_operation_id(source) {
        return Ok(None);
    }
    let Some(record) = read_dir_json(commands, &format!("{source}.applied.json"))? else {
        return Ok(None);
    };
    let owner: BatchUndoQuote = serde_json::from_value(record["quote"].clone())?;
    let mut expected = quote.clone();
    expected.command.clone_from(&owner.command);
    expected.revision = owner.revision;
    expected.redo_of = None;
    if owner != expected || owner.id()? != source || record["effect"] != owner.effect(source, true)
    {
        return Ok(None);
    }
    let Some(recorded_witnesses) = record["redoWitnesses"].as_array() else {
        return Ok(None);
    };
    if recorded_witnesses.len() != quote.files.len() {
        return Ok(None);
    }
    let witness_set: HashSet<&str> = recorded_witnesses
        .iter()
        .filter_map(Value::as_str)
        .collect();
    if witness_set.len() != quote.files.len() {
        return Ok(None);
    }

    let mut images = HashMap::with_capacity(quote.files.len());
    for entry in &quote.files {
        if !witness_set.contains(entry.write_id.as_str()) {
            return Ok(None);
        }
        let Some(orig) = originals.get(&entry.write_id) else {
            return Ok(None);
        };
        let Some(witness) = read_dir_json(commands, &redo_image_name(&entry.write_id))? else {
            return Ok(None);
        };
        let Some(encoded) = witness["content"]
            .as_str()
            .filter(|_| witness["writeId"] == entry.write_id)
        else {
            return Ok(None);
        };
        let bytes = STANDARD.decode(encoded).map_err(io::Error::other)?;
        if !bytes_match(&bytes, &orig.written_digest, orig.written_bytes) {
            return Ok(None);
        }
        images.insert(entry.write_id.clone(), bytes);
    }
    Ok(Some((owner.command, images)))
}

// ── Shared filesystem & journal utilities ─────────────────────────────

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

fn open_verified_parent(
    root: &Path,
    relative: &str,
    expected_root: [u64; 2],
) -> Result<(File, String), UndoError> {
    wi_validate_relative_path(&json!(relative)).map_err(|_| UndoError::Changed)?;
    let root_fd =
        File::from(open(root, DIRECTORY_FLAGS, Mode::empty()).map_err(|_| UndoError::Changed)?);
    let root_st = fstat(&root_fd).map_err(journal_errno)?;
    if [root_st.st_dev as u64, root_st.st_ino as u64] != expected_root {
        return Err(UndoError::Changed);
    }
    let parts: Vec<&str> = relative.split('/').collect();
    let Some((&filename, parents)) = parts.split_last() else {
        return Err(UndoError::Changed);
    };
    if filename.is_empty() || matches!(filename, "." | "..") {
        return Err(UndoError::Changed);
    }
    let mut dir = root_fd;
    for segment in parents {
        if segment.is_empty() || matches!(*segment, "." | "..") {
            return Err(UndoError::Changed);
        }
        dir = File::from(
            openat(&dir, *segment, DIRECTORY_FLAGS, Mode::empty())
                .map_err(|_| UndoError::Changed)?,
        );
    }
    Ok((dir, filename.to_owned()))
}

fn sync_parent_dir(root: &Path, relative: &str, expected_root: [u64; 2]) -> Result<(), UndoError> {
    let (parent, _) = open_verified_parent(root, relative, expected_root)?;
    fsync(&parent).map_err(journal_errno)
}

fn unlink_verified_file(
    root: &Path,
    relative: &str,
    expected_root: [u64; 2],
    expected_digest: &str,
    expected_bytes: u64,
    expected_identity: [u64; 2],
) -> Result<(), UndoError> {
    let (parent, filename) = open_verified_parent(root, relative, expected_root)?;
    flock(&parent, FlockOperation::LockExclusive).map_err(journal_errno)?;
    let (reopened, _) = open_verified_parent(root, relative, expected_root)?;
    let parent_st = fstat(&parent).map_err(journal_errno)?;
    let reopened_st = fstat(&reopened).map_err(journal_errno)?;
    if parent_st.st_dev != reopened_st.st_dev || parent_st.st_ino != reopened_st.st_ino {
        return Err(UndoError::Changed);
    }
    let file = File::from(
        openat(
            &parent,
            filename.as_str(),
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::empty(),
        )
        .map_err(|_| UndoError::Changed)?,
    );
    let st = fstat(&file).map_err(journal_errno)?;
    if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile
        || st.st_nlink != 1
        || [st.st_dev as u64, st.st_ino as u64] != expected_identity
    {
        return Err(UndoError::Changed);
    }
    let mut bytes = Vec::new();
    file.take((MAX_IMAGE_BYTES as u64).saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|_| UndoError::Changed)?;
    if !bytes_match(&bytes, expected_digest, expected_bytes) {
        return Err(UndoError::Changed);
    }
    let current_st = statat(&parent, filename.as_str(), AtFlags::SYMLINK_NOFOLLOW)
        .map_err(|_| UndoError::Changed)?;
    if [current_st.st_dev as u64, current_st.st_ino as u64] != expected_identity {
        return Err(UndoError::Changed);
    }
    unlinkat(&parent, filename.as_str(), AtFlags::empty()).map_err(journal_errno)?;
    fsync(&parent).map_err(journal_errno)
}

fn resume_created_file(
    root: &Path,
    relative: &str,
    expected_root: [u64; 2],
    stage: &str,
    staged_identity: [u64; 2],
    replacement: &[u8],
) -> Result<(), UndoError> {
    let (parent, filename) = open_verified_parent(root, relative, expected_root)?;
    flock(&parent, FlockOperation::LockExclusive).map_err(journal_errno)?;
    let (reopened, _) = open_verified_parent(root, relative, expected_root)?;
    let parent_st = fstat(&parent).map_err(journal_errno)?;
    let reopened_st = fstat(&reopened).map_err(journal_errno)?;
    if parent_st.st_dev != reopened_st.st_dev || parent_st.st_ino != reopened_st.st_ino {
        return Err(UndoError::Changed);
    }
    match statat(&parent, filename.as_str(), AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) => {
            if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile
                || [{ st.st_dev }, { st.st_ino }] != staged_identity
            {
                return Err(UndoError::Changed);
            }
            let file = File::from(
                openat(
                    &parent,
                    filename.as_str(),
                    OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
                    Mode::empty(),
                )
                .map_err(|_| UndoError::Changed)?,
            );
            let mut bytes = Vec::new();
            file.take((MAX_IMAGE_BYTES as u64).saturating_add(1))
                .read_to_end(&mut bytes)
                .map_err(|_| UndoError::Changed)?;
            if bytes != replacement {
                return Err(UndoError::Changed);
            }
            match unlinkat(&parent, stage, AtFlags::empty()) {
                Ok(()) | Err(Errno::NOENT) => {}
                Err(error) => return Err(journal_errno(error)),
            }
            fsync(&parent).map_err(journal_errno)
        }
        Err(Errno::NOENT) => {
            let staged_file = File::from(
                openat(
                    &parent,
                    stage,
                    OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
                    Mode::empty(),
                )
                .map_err(|_| UndoError::Changed)?,
            );
            let st = fstat(&staged_file).map_err(journal_errno)?;
            if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile
                || st.st_nlink != 1
                || [st.st_dev as u64, st.st_ino as u64] != staged_identity
            {
                return Err(UndoError::Changed);
            }
            let mut bytes = Vec::new();
            staged_file
                .take((MAX_IMAGE_BYTES as u64).saturating_add(1))
                .read_to_end(&mut bytes)
                .map_err(|_| UndoError::Changed)?;
            if bytes != replacement {
                return Err(UndoError::Changed);
            }
            linkat(&parent, stage, &parent, filename.as_str(), AtFlags::empty())
                .map_err(journal_errno)?;
            unlinkat(&parent, stage, AtFlags::empty()).map_err(journal_errno)?;
            fsync(&parent).map_err(journal_errno)
        }
        Err(error) => Err(journal_errno(error)),
    }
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

fn open_history_session(data_root: &Path, workspace: &str, create: bool) -> io::Result<File> {
    let root = File::from(open(data_root, DIRECTORY_FLAGS, Mode::empty())?);
    let sessions = open_history_dir(&root, "project_sessions", create)?;
    let id = md5_hex(workspace.as_bytes());
    open_history_dir(&sessions, &id[..12], create)
}

fn open_history_dir(parent: &File, name: &str, create: bool) -> io::Result<File> {
    if create {
        match mkdirat(parent, name, Mode::RWXU) {
            Ok(()) => parent.sync_all()?,
            Err(Errno::EXIST) => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(File::from(openat(
        parent,
        name,
        DIRECTORY_FLAGS,
        Mode::empty(),
    )?))
}

fn read_dir_json(directory: &File, name: &str) -> io::Result<Option<Value>> {
    let file = match openat(
        directory,
        name,
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(file) => File::from(file),
        Err(Errno::NOENT) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if !file.metadata()?.is_file() {
        return Err(invalid_journal());
    }
    serde_json::from_reader(file.take((MAX_IMAGE_BYTES * 2) as u64))
        .map(Some)
        .map_err(io::Error::other)
}

fn publish_dir_json(
    directory: &File,
    name: &str,
    tmp_token: &str,
    record: &Value,
) -> io::Result<()> {
    let temporary = format!(".record-{tmp_token}.tmp");
    match unlinkat(directory, temporary.as_str(), AtFlags::empty()) {
        Ok(()) | Err(Errno::NOENT) => {}
        Err(error) => return Err(error.into()),
    }
    if statat(directory, name, AtFlags::SYMLINK_NOFOLLOW).is_ok() {
        return Err(invalid_journal());
    }
    let mut file = File::from(openat(
        directory,
        temporary.as_str(),
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )?);
    let result = (|| -> io::Result<()> {
        serde_json::to_writer(&mut file, record)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        linkat(
            directory,
            temporary.as_str(),
            directory,
            name,
            AtFlags::empty(),
        )?;
        directory.sync_all()
    })();
    let removed = unlinkat(directory, temporary.as_str(), AtFlags::empty());
    result?;
    removed?;
    directory.sync_all()
}

fn derive_file_op_id(batch_op: &str, write_id: &str) -> String {
    let digest = Sha256::digest(format!("{batch_op}:{write_id}").as_bytes());
    hex::encode(&digest[..16])
}

fn redo_image_name(write_id: &str) -> String {
    format!("{write_id}.redo-image.json")
}

fn is_operation_id(value: &str) -> bool {
    value.len() == 32
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn bytes_match(current: &[u8], expected_digest: &str, expected_bytes: u64) -> bool {
    current.len() as u64 == expected_bytes && blake2b_256_hex(current) == expected_digest
}

fn invalid_journal() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "The project undo evidence does not match the retained write",
    )
}

fn journal_errno(error: Errno) -> UndoError {
    UndoError::Journal(io::Error::from(error))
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

fn matches_multi_state(turn: &Value, quote: &BatchUndoQuote, state: &str) -> bool {
    let block = &turn["projection"]["fileChanges"];
    if turn["currentAttemptId"] != quote.attempt
        || block["taskId"] != quote.task
        || block["state"] != state
        || block["commandId"] != quote.command
    {
        return false;
    }
    let Some(files) = block["files"].as_array() else {
        return false;
    };
    if files.len() != quote.files.len() {
        return false;
    }
    let expected: HashMap<&str, &str> = quote
        .files
        .iter()
        .map(|entry| (entry.write_id.as_str(), entry.path.as_str()))
        .collect();
    let mut seen: HashSet<&str> = HashSet::with_capacity(files.len());
    files.iter().all(|file| {
        let (Some(write_id), Some(path), Some(root_path)) = (
            file["changeId"].as_str(),
            file["path"].as_str(),
            file["rootPath"].as_str(),
        ) else {
            return false;
        };
        root_path == quote.workspace
            && seen.insert(write_id)
            && expected.get(write_id) == Some(&path)
    })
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

async fn proof_all(
    routes: &NativeRoutes,
    owner: i64,
    task: &str,
    expected_by_write_id: &HashMap<String, String>,
) -> Result<Option<(Vec<String>, HashMap<String, Value>)>, UndoError> {
    let mut after = 0;
    let mut entered: HashMap<String, Value> = HashMap::with_capacity(expected_by_write_id.len());
    let mut returned: HashSet<String> = HashSet::with_capacity(expected_by_write_id.len());
    let mut write_order: Vec<String> = Vec::with_capacity(expected_by_write_id.len());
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
            let Some(op_id) = effect["operationId"].as_str() else {
                return Ok(None);
            };
            if !expected_by_write_id.contains_key(op_id)
                || !event["toolName"]
                    .as_str()
                    .is_some_and(tofu_contracts::project_file_write::supports_managed_replacement)
            {
                return Ok(None);
            }
            let reference = &effect["reconciliation"];
            if effect["state"] == "entered" && reference["kind"] == "project_file_write" {
                if entered
                    .get(op_id)
                    .is_some_and(|previous| previous != reference)
                {
                    return Ok(None);
                }
                entered.insert(op_id.to_owned(), reference.clone());
            }
            if effect["state"] == "returned"
                && event["isError"] == false
                && entered.get(op_id) == Some(reference)
                && returned.insert(op_id.to_owned())
            {
                write_order.push(op_id.to_owned());
            }
        }
    }
    if entered.len() != expected_by_write_id.len()
        || returned.len() != expected_by_write_id.len()
        || write_order.len() != expected_by_write_id.len()
    {
        return Ok(None);
    }
    Ok(Some((write_order, entered)))
}

async fn refresh_turn(
    routes: &NativeRoutes,
    owner: i64,
    conversation: &str,
    turn_id: &str,
) -> Result<Value, UndoError> {
    routes
        .query(
            "turn.get",
            fields(json!({
                "conversation_id":conversation,"user_id":owner,"turn_id":turn_id
            })),
        )
        .await
        .map_err(UndoError::Storage)
}

async fn update_projection(
    routes: &NativeRoutes,
    owner: i64,
    conversation: &str,
    turn_id: &str,
    is_redo: bool,
    operation: &str,
    revision: u64,
    projection: &Value,
    phase: &str,
) -> Result<Value, RouteStorageError> {
    let op_name = if is_redo { "redo" } else { "undo" };
    routes
        .command(
            "turn.projection.update",
            fields(json!({
                "conversation_id":conversation,"user_id":owner,"turn_id":turn_id,
                "expected_projection_revision":revision,"projection":projection,"preserve_activity":false
            })),
            Some(format!("managed-file-{op_name}:{operation}:{phase}")),
        )
        .await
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::ApiStoragePort;
    use std::os::unix::fs::MetadataExt;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};
    use tofu_project::file_write_journal::Replacement;

    struct MultiUndoStore {
        owner: i64,
        conversation: String,
        attempt: Mutex<Value>,
        events: Mutex<Vec<Value>>,
        turn: Mutex<Value>,
        refuse_settlement: std::sync::atomic::AtomicBool,
    }

    impl ApiStoragePort for MultiUndoStore {
        fn bound_sqlite_owner(&self) -> Option<u64> {
            Some(self.owner as u64)
        }

        fn query(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            match operation {
                "turn.attempt.get" => Ok(self.attempt.lock().unwrap().clone()),
                "event.list" => {
                    let after = payload
                        .get("after_sequence")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let limit =
                        payload.get("limit").and_then(Value::as_u64).unwrap_or(500) as usize;
                    let rows: Vec<Value> = self
                        .events
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|row| row["sequence"].as_u64().is_some_and(|seq| seq > after))
                        .take(limit)
                        .cloned()
                        .collect();
                    Ok(Value::Array(rows))
                }
                "turn.get" => Ok(self.turn.lock().unwrap().clone()),
                "conversation.get" => Ok(json!({
                    "metadata": {
                        "id": self.conversation,
                        "rev": 5,
                    }
                })),
                other => panic!("unexpected query in managed_undo test: {other}"),
            }
        }

        fn command(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            assert_eq!(operation, "turn.projection.update");
            let state = &payload["projection"]["fileChanges"]["state"];
            if matches!(state.as_str(), Some("undone" | "applied"))
                && self
                    .refuse_settlement
                    .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                return Err(RouteStorageError::new(
                    "database_conflict",
                    "Injected settlement failure",
                    false,
                    None,
                    None,
                ));
            }
            let expected = payload["expected_projection_revision"]
                .as_u64()
                .expect("expected_projection_revision");
            let mut turn = self.turn.lock().unwrap();
            let current = turn["projectionRevision"].as_u64().unwrap_or(0);
            if current != expected {
                return Err(RouteStorageError::new(
                    "database_conflict",
                    "Turn projection revision mismatch",
                    false,
                    None,
                    None,
                ));
            }
            turn["projection"] = payload["projection"].clone();
            turn["projectionRevision"] = json!(current + 1);
            Ok(json!({ "ok": true, "projectionRevision": current + 1 }))
        }
    }

    fn test_principal() -> AuthContext {
        AuthContext {
            key_id: "managed-undo-test".to_owned(),
            name: "managed-undo-test".to_owned(),
            scopes: ["chat".to_owned()].into_iter().collect(),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(1),
            account_user_id: String::new(),
            tenant_id: None,
        }
    }

    fn setup_workspace_fixture(
        conversation: &str,
        attempt_id: &str,
        turn_id: &str,
    ) -> (
        tempfile::TempDir,
        PathBuf,
        PathBuf,
        [u64; 2],
        Arc<MultiUndoStore>,
        Arc<NativeRoutes>,
        AuthContext,
    ) {
        let temp = tempfile::tempdir().unwrap();
        let data_dir = temp.path().canonicalize().unwrap();
        let principal = test_principal();
        let store = Arc::new(MultiUndoStore {
            owner: 1,
            conversation: conversation.to_owned(),
            attempt: Mutex::new(Value::Null),
            events: Mutex::new(Vec::new()),
            turn: Mutex::new(Value::Null),
            refuse_settlement: false.into(),
        });
        let routes = NativeRoutes::with_store(store.clone()).with_data_dir(data_dir.clone());
        let base_cfg = fields(json!({ "model": "fixture" }));
        let Ok(attempt_config) = super::super::turn_submit::ordinary_config(
            &routes,
            &principal,
            1,
            conversation,
            None,
            &base_cfg,
            None,
            None,
        ) else {
            panic!("ordinary_config failed to prepare managed workspace");
        };
        let workspace = PathBuf::from(attempt_config["projectPath"].as_str().unwrap());
        let meta = std::fs::metadata(&workspace).unwrap();
        let root_identity = [meta.dev(), meta.ino()];
        let task_id = format!("conversation-attempt:{attempt_id}");
        *store.attempt.lock().unwrap() = json!({
            "attemptId": attempt_id,
            "taskId": task_id,
            "conversationId": conversation,
            "turnId": turn_id,
            "status": "completed",
            "config": Value::Object(attempt_config),
        });
        (
            temp,
            data_dir,
            workspace,
            root_identity,
            store,
            routes,
            principal,
        )
    }

    fn commit_journal_write(
        data_dir: &Path,
        workspace: &Path,
        root_identity: [u64; 2],
        conversation: &str,
        task_id: &str,
        change_id: &str,
        rel_path: &str,
        previous: Option<&[u8]>,
        next: &[u8],
    ) -> Value {
        let target = workspace.join(rel_path);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        if let Some(prev) = previous {
            std::fs::write(&target, prev).unwrap();
        }
        let replacement = Replacement {
            change_id,
            root: workspace.to_str().unwrap(),
            root_identity,
            path: rel_path,
            conversation,
            task: task_id,
            previous,
            content: next,
        };
        let reference = replacement.reference();
        let locked = replacement.lock(data_dir).unwrap();
        locked
            .prepare(&format!(".tofu_atomic_{change_id}"), [1, 1])
            .unwrap();
        std::fs::write(&target, next).unwrap();
        locked.commit().unwrap();
        reference
    }

    fn tool_effect_pair(seq_start: u64, change_id: &str, reference: &Value) -> [Value; 2] {
        [
            json!({
                "sequence": seq_start,
                "event": {
                    "type": "tool_effect",
                    "toolName": "write_file",
                    "isError": false,
                    "executionEffect": {
                        "operationId": change_id,
                        "recovery": "reconcile",
                        "state": "entered",
                        "reconciliation": reference,
                    }
                }
            }),
            json!({
                "sequence": seq_start + 1,
                "event": {
                    "type": "tool_effect",
                    "toolName": "write_file",
                    "isError": false,
                    "executionEffect": {
                        "operationId": change_id,
                        "recovery": "reconcile",
                        "state": "returned",
                        "reconciliation": reference,
                    }
                }
            }),
        ]
    }

    #[tokio::test]
    async fn single_created_file_refuses_conflicts_and_resumes_unsettled_undo() {
        let conversation = "conv-single-create";
        let attempt_id = "att-single-create";
        let turn_id = "turn-single-create";
        let task_id = format!("conversation-attempt:{attempt_id}");
        let (_temp, data_dir, workspace, root_identity, store, routes, principal) =
            setup_workspace_fixture(conversation, attempt_id, turn_id);
        let path = "nested/new.txt";
        let target = workspace.join(path);
        let write_id = "11111111111111111111111111111111";
        let content = b"created bytes\n";
        let reference = commit_journal_write(
            &data_dir,
            &workspace,
            root_identity,
            conversation,
            &task_id,
            write_id,
            path,
            None,
            content,
        );
        *store.events.lock().unwrap() = tool_effect_pair(1, write_id, &reference).into();
        let initial = json!({
            "turnId": turn_id,
            "conversationId": conversation,
            "currentAttemptId": attempt_id,
            "actor": "assistant",
            "status": "completed",
            "projectionRevision": 10,
            "projection": {"fileChanges": {
                "blockId": "file-changes",
                "taskId": task_id,
                "count": 1,
                "state": "applied",
                "undoAvailable": true,
                "truncated": false,
                "files": [{"path":path, "rootPath":workspace, "action":"created", "changeId":write_id}],
            }},
        });
        *store.turn.lock().unwrap() = initial.clone();
        let command = |turn, operation, id, revision| {
            apply(
                &routes,
                &principal,
                1,
                conversation,
                turn_id,
                turn,
                operation,
                id,
                revision,
            )
        };

        std::fs::write(&target, b"changed since creation").unwrap();
        assert!(matches!(
            command(&initial, "undo", "undo-create", 10).await,
            Err(UndoError::Changed)
        ));
        assert_eq!(std::fs::read(&target).unwrap(), b"changed since creation");
        assert_eq!(*store.turn.lock().unwrap(), initial);

        std::fs::write(&target, content).unwrap();
        let alias = workspace.join("alias.txt");
        std::fs::hard_link(&target, &alias).unwrap();
        assert!(matches!(
            command(&initial, "undo", "undo-create", 10).await,
            Err(UndoError::Changed)
        ));
        assert_eq!(std::fs::read(&alias).unwrap(), content);
        assert_eq!(*store.turn.lock().unwrap(), initial);
        std::fs::remove_file(&alias).unwrap();

        store
            .refuse_settlement
            .store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(matches!(
            command(&initial, "undo", "undo-create", 10).await,
            Err(UndoError::Storage(_))
        ));
        assert!(!target.exists());
        let pending = store.turn.lock().unwrap().clone();
        assert_eq!(pending["projectionRevision"], 11);
        assert_eq!(pending["projection"]["fileChanges"]["state"], "undoing");
        let resume = &pending["projection"]["fileChanges"]["effect"]["resumeRequest"];
        assert_eq!(
            *resume,
            json!({"commandId":"undo-create","expectedProjectionRevision":10})
        );
        assert!(matches!(
            command(&pending, "undo", "another-command", 11).await,
            Err(UndoError::Changed)
        ));
        assert_eq!(*store.turn.lock().unwrap(), pending);

        let reply = command(
            &pending,
            "undo",
            resume["commandId"].as_str().unwrap(),
            resume["expectedProjectionRevision"].as_u64().unwrap(),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(reply["effect"]["undone"], 1);
        assert!(!target.exists());
        let undone = store.turn.lock().unwrap().clone();
        assert!(undone["projection"]["fileChanges"]["effect"]["resumeRequest"].is_null());
        let replay = command(&undone, "undo", "undo-create", 10)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(replay["idempotentReplay"], true);

        std::fs::write(&target, b"unrelated occupant").unwrap();
        assert!(matches!(
            command(&undone, "redo", "redo-create", 12).await,
            Err(UndoError::Changed)
        ));
        assert_eq!(std::fs::read(&target).unwrap(), b"unrelated occupant");
        assert_eq!(*store.turn.lock().unwrap(), undone);

        std::fs::remove_file(&target).unwrap();
        let redo_of = undone["projection"]["fileChanges"]["effect"]["undoReceipt"]
            .as_str()
            .unwrap();
        let mut pending = undone.clone();
        pending["projection"] =
            plan_file_changes_transition("redo", "redo-create", undone.as_object().unwrap(), true)
                .unwrap()["pendingProjection"]
                .clone();
        pending["projectionRevision"] = json!(13);
        let block = &mut pending["projection"]["fileChanges"];
        block["undoAvailable"] = json!(false);
        block["effect"] = json!({
            "undoReceipt": redo_of,
            "resumeRequest": {"commandId":"redo-create","expectedProjectionRevision":12},
        });
        let (quote, references) = prove_multi_quote(
            &routes,
            &principal,
            1,
            conversation,
            turn_id,
            &pending,
            "redo-create",
            12,
            Some(redo_of),
        )
        .await
        .unwrap()
        .unwrap();
        {
            let journal = MultiUndoJournal::open(&data_dir, quote, &references)
                .unwrap()
                .unwrap();
            journal
                .reserve(&pending["projection"]["fileChanges"])
                .unwrap();
            let file = &journal.files[0];
            let stage = format!(".tofu_atomic_{}", file.file_op_id);
            let result = with_scope(&workspace, path, root_identity, |fs| {
                Ok(fs.create_journaled_file(
                    path,
                    content,
                    root_identity,
                    &stage,
                    &mut |identity| {
                        journal.prepare_file_intent(file, None, &stage, identity)?;
                        std::fs::write(&target, b"late occupant")
                    },
                ))
            })
            .unwrap();
            assert!(matches!(
                journal.finish_create(file, result),
                Err(UndoError::Changed)
            ));
            assert!(journal.file_intent(file).unwrap().is_none());
            assert_eq!(std::fs::read(&target).unwrap(), b"late occupant");
        }
        *store.turn.lock().unwrap() = pending.clone();
        std::fs::remove_file(&target).unwrap();

        store
            .refuse_settlement
            .store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(matches!(
            command(&pending, "redo", "redo-create", 12).await,
            Err(UndoError::Storage(_))
        ));
        assert_eq!(std::fs::read(&target).unwrap(), content);
        let pending = store.turn.lock().unwrap().clone();
        assert_eq!(pending["projection"]["fileChanges"]["state"], "redoing");
        assert_eq!(
            pending["projection"]["fileChanges"]["effect"]["resumeRequest"],
            json!({"commandId":"redo-create","expectedProjectionRevision":12})
        );

        // The applied journal is authoritative. A retry settles the projection
        // without publishing another file over a subsequent external edit.
        std::fs::write(&target, b"edited after redo").unwrap();
        let reply = command(&pending, "redo", "redo-create", 12)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reply["effect"]["redone"], 1);
        assert_eq!(std::fs::read(&target).unwrap(), b"edited after redo");
    }

    #[tokio::test]
    async fn multi_file_undo_and_redo_roundtrip_and_idempotent_replay() {
        let conversation = "conv-multi-roundtrip";
        let attempt_id = "att-multi-1";
        let turn_id = "turn-multi-1";
        let task_id = format!("conversation-attempt:{attempt_id}");
        let (_temp, data_dir, workspace, root_identity, store, routes, principal) =
            setup_workspace_fixture(conversation, attempt_id, turn_id);

        let id_a = "11111111111111111111111111111111";
        let id_b = "22222222222222222222222222222222";
        let id_c = "33333333333333333333333333333333";

        let ref_a = commit_journal_write(
            &data_dir,
            &workspace,
            root_identity,
            conversation,
            &task_id,
            id_a,
            "a.txt",
            Some(b"original a\n"),
            b"updated a\n",
        );
        let ref_b = commit_journal_write(
            &data_dir,
            &workspace,
            root_identity,
            conversation,
            &task_id,
            id_b,
            "nested/b.txt",
            Some(b"original b\n"),
            b"updated b\n",
        );
        let ref_c = commit_journal_write(
            &data_dir,
            &workspace,
            root_identity,
            conversation,
            &task_id,
            id_c,
            "c.txt",
            None,
            b"created c\n",
        );

        let mut events = Vec::new();
        events.extend(tool_effect_pair(1, id_a, &ref_a));
        events.extend(tool_effect_pair(3, id_b, &ref_b));
        events.extend(tool_effect_pair(5, id_c, &ref_c));
        *store.events.lock().unwrap() = events;

        let initial_turn = json!({
            "turnId": turn_id,
            "conversationId": conversation,
            "currentAttemptId": attempt_id,
            "actor": "assistant",
            "status": "completed",
            "projectionRevision": 10,
            "projection": {
                "content": "Updated three files.",
                "fileChanges": {
                    "blockId": "file-changes",
                    "taskId": task_id,
                    "count": 3,
                    "state": "applied",
                    "undoAvailable": false,
                    "truncated": false,
                    "files": [
                        {"path": "a.txt", "rootPath": workspace.to_str().unwrap(), "action": "written", "changeId": id_a},
                        {"path": "nested/b.txt", "rootPath": workspace.to_str().unwrap(), "action": "written", "changeId": id_b},
                        {"path": "c.txt", "rootPath": workspace.to_str().unwrap(), "action": "created", "changeId": id_c},
                    ],
                }
            }
        });
        *store.turn.lock().unwrap() = initial_turn.clone();

        // 1. Multi-file Undo executes in reverse write order (c.txt -> nested/b.txt -> a.txt).
        let Ok(Some(undone)) = apply(
            &routes,
            &principal,
            1,
            conversation,
            turn_id,
            &initial_turn,
            "undo",
            "cmd-multi-undo-1",
            10,
        )
        .await
        else {
            panic!("multi-file undo should succeed");
        };
        assert_eq!(undone["idempotentReplay"], json!(false));
        assert_eq!(undone["effect"]["ok"], json!(true));
        assert_eq!(undone["effect"]["undone"], json!(3));
        assert_eq!(undone["effect"]["failed"], json!(0));
        assert_eq!(
            undone["effect"]["files"],
            json!(["c.txt", "nested/b.txt", "a.txt"])
        );
        let receipt = undone["effect"]["undoReceipt"]
            .as_str()
            .expect("undoReceipt string")
            .to_owned();
        assert_eq!(
            undone["turn"]["projection"]["fileChanges"]["state"],
            json!("undone")
        );
        assert_eq!(
            undone["turn"]["projection"]["fileChanges"]["undoAvailable"],
            json!(true)
        );
        assert_eq!(
            std::fs::read(workspace.join("a.txt")).unwrap(),
            b"original a\n"
        );
        assert_eq!(
            std::fs::read(workspace.join("nested/b.txt")).unwrap(),
            b"original b\n"
        );
        assert!(!workspace.join("c.txt").exists());

        // 2. Idempotent replay of the exact settled undo returns cached receipt without touching disk.
        let settled_undone = store.turn.lock().unwrap().clone();
        let Ok(Some(replay)) = apply(
            &routes,
            &principal,
            1,
            conversation,
            turn_id,
            &settled_undone,
            "undo",
            "cmd-multi-undo-1",
            10,
        )
        .await
        else {
            panic!("idempotent replay of multi-file undo should succeed");
        };
        assert_eq!(replay["idempotentReplay"], json!(true));
        assert_eq!(replay["effect"], undone["effect"]);

        // 3. Multi-file Redo executes in forward write order (a.txt -> nested/b.txt -> c.txt).
        let redo_rev = settled_undone["projectionRevision"].as_u64().unwrap();
        let Ok(Some(redone)) = apply(
            &routes,
            &principal,
            1,
            conversation,
            turn_id,
            &settled_undone,
            "redo",
            "cmd-multi-redo-1",
            redo_rev,
        )
        .await
        else {
            panic!("multi-file redo should succeed");
        };
        assert_eq!(redone["idempotentReplay"], json!(false));
        assert_eq!(redone["effect"]["ok"], json!(true));
        assert_eq!(redone["effect"]["redone"], json!(3));
        assert_eq!(redone["effect"]["failed"], json!(0));
        assert_eq!(
            redone["effect"]["files"],
            json!(["a.txt", "nested/b.txt", "c.txt"])
        );
        assert_eq!(redone["effect"]["undoReceipt"], json!(receipt));
        assert_eq!(
            redone["turn"]["projection"]["fileChanges"]["state"],
            json!("applied")
        );
        assert_eq!(
            std::fs::read(workspace.join("a.txt")).unwrap(),
            b"updated a\n"
        );
        assert_eq!(
            std::fs::read(workspace.join("nested/b.txt")).unwrap(),
            b"updated b\n"
        );
        assert_eq!(
            std::fs::read(workspace.join("c.txt")).unwrap(),
            b"created c\n"
        );
    }

    #[tokio::test]
    async fn multi_file_refuses_when_one_file_lacks_proof_or_redo_witness() {
        let conversation = "conv-multi-refusal";
        let attempt_id = "att-multi-refusal";
        let turn_id = "turn-multi-refusal";
        let task_id = format!("conversation-attempt:{attempt_id}");
        let (_temp, data_dir, workspace, root_identity, store, routes, principal) =
            setup_workspace_fixture(conversation, attempt_id, turn_id);

        let id_a = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let id_b = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

        let ref_a = commit_journal_write(
            &data_dir,
            &workspace,
            root_identity,
            conversation,
            &task_id,
            id_a,
            "a.txt",
            Some(b"old a\n"),
            b"new a\n",
        );
        let ref_b = commit_journal_write(
            &data_dir,
            &workspace,
            root_identity,
            conversation,
            &task_id,
            id_b,
            "b.txt",
            Some(b"old b\n"),
            b"new b\n",
        );

        let turn = json!({
            "turnId": turn_id,
            "conversationId": conversation,
            "currentAttemptId": attempt_id,
            "actor": "assistant",
            "status": "completed",
            "projectionRevision": 4,
            "projection": {
                "content": "Updated two files.",
                "fileChanges": {
                    "blockId": "file-changes",
                    "taskId": task_id,
                    "count": 2,
                    "state": "applied",
                    "undoAvailable": false,
                    "truncated": false,
                    "files": [
                        {"path": "a.txt", "rootPath": workspace.to_str().unwrap(), "action": "written", "changeId": id_a},
                        {"path": "b.txt", "rootPath": workspace.to_str().unwrap(), "action": "written", "changeId": id_b},
                    ],
                }
            }
        });
        *store.turn.lock().unwrap() = turn.clone();

        // Case 1: Only a.txt has an event proof; b.txt lacks event proof -> Ok(None) (501 refusal), zero mutations.
        *store.events.lock().unwrap() = tool_effect_pair(1, id_a, &ref_a).to_vec();
        match apply(
            &routes,
            &principal,
            1,
            conversation,
            turn_id,
            &turn,
            "undo",
            "cmd-missing-proof",
            4,
        )
        .await
        {
            Ok(None) => {}
            _ => panic!("missing event proof for one file must return Ok(None)"),
        }
        assert_eq!(std::fs::read(workspace.join("a.txt")).unwrap(), b"new a\n");
        assert_eq!(std::fs::read(workspace.join("b.txt")).unwrap(), b"new b\n");
        assert_eq!(store.turn.lock().unwrap()["projectionRevision"], json!(4));

        // Add b.txt proof so both files are proven; verify external edit to b.txt refuses atomically (a.txt untouched).
        let mut full_events = tool_effect_pair(1, id_a, &ref_a).to_vec();
        full_events.extend(tool_effect_pair(3, id_b, &ref_b));
        *store.events.lock().unwrap() = full_events;

        std::fs::write(workspace.join("b.txt"), b"external user edit\n").unwrap();
        match apply(
            &routes,
            &principal,
            1,
            conversation,
            turn_id,
            &turn,
            "undo",
            "cmd-changed-b",
            4,
        )
        .await
        {
            Err(UndoError::Changed) => {}
            _ => panic!("externally edited second file must fail pre-flight with Changed"),
        }
        assert_eq!(std::fs::read(workspace.join("a.txt")).unwrap(), b"new a\n");
        assert_eq!(
            std::fs::read(workspace.join("b.txt")).unwrap(),
            b"external user edit\n"
        );
        assert_eq!(store.turn.lock().unwrap()["projectionRevision"], json!(4));

        // Restore b.txt and perform undo, then withhold b.txt's redo witness -> redo must return Ok(None) (501).
        std::fs::write(workspace.join("b.txt"), b"new b\n").unwrap();
        let Ok(Some(_)) = apply(
            &routes,
            &principal,
            1,
            conversation,
            turn_id,
            &turn,
            "undo",
            "cmd-valid-undo",
            4,
        )
        .await
        else {
            panic!("valid two-file undo should succeed");
        };
        assert_eq!(std::fs::read(workspace.join("a.txt")).unwrap(), b"old a\n");
        assert_eq!(std::fs::read(workspace.join("b.txt")).unwrap(), b"old b\n");

        let session = md5_hex(workspace.to_str().unwrap().as_bytes());
        let commands_dir = data_dir
            .join("project_sessions")
            .join(&session[..12])
            .join("undo-commands-v1");
        let b_witness = commands_dir.join(format!("{id_b}.redo-image.json"));
        let withheld = commands_dir.join("withheld-b-redo-witness");
        std::fs::rename(&b_witness, &withheld).unwrap();

        let undone_turn = store.turn.lock().unwrap().clone();
        let undone_rev = undone_turn["projectionRevision"].as_u64().unwrap();
        match apply(
            &routes,
            &principal,
            1,
            conversation,
            turn_id,
            &undone_turn,
            "redo",
            "cmd-withheld-redo",
            undone_rev,
        )
        .await
        {
            Ok(None) => {}
            _ => panic!("withheld redo witness for one file must return Ok(None)"),
        }
        assert_eq!(std::fs::read(workspace.join("a.txt")).unwrap(), b"old a\n");
        assert_eq!(std::fs::read(workspace.join("b.txt")).unwrap(), b"old b\n");
        assert_eq!(
            store.turn.lock().unwrap()["projectionRevision"],
            json!(undone_rev)
        );
    }

    #[tokio::test]
    async fn project_file_actions_resume_exact_legacy_pending_commands() {
        let conversation = "conv-project-legacy-resume";
        let attempt_id = "att-project-legacy-resume";
        let turn_id = "turn-project-legacy-resume";
        let task_id = format!("conversation-attempt:{attempt_id}");
        let write_id = "44444444444444444444444444444444";
        let file = "notes.txt";
        let (_temp, data_dir, workspace, root_identity, store, routes, principal) =
            setup_workspace_fixture(conversation, attempt_id, turn_id);
        let reference = commit_journal_write(
            &data_dir,
            &workspace,
            root_identity,
            conversation,
            &task_id,
            write_id,
            file,
            Some(b"before"),
            b"after",
        );
        *store.events.lock().unwrap() = tool_effect_pair(1, write_id, &reference).into();
        let mut turn = json!({
            "turnId": turn_id,
            "conversationId": conversation,
            "currentAttemptId": attempt_id,
            "actor": "assistant",
            "status": "completed",
            "projection": {"fileChanges": {
                "blockId": "file-changes",
                "taskId": task_id,
                "count": 1,
                "undoAvailable": false,
                "files": [{
                    "path": file,
                    "rootPath": workspace,
                    "action": "written",
                    "changeId": write_id,
                }],
            }},
        });
        let mut undo_receipt: Option<String> = None;
        let headers = HeaderMap::from_iter([(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("application/json"),
        )]);
        let body = json!({"taskId": task_id}).to_string();
        for (operation, endpoint, revision, pending_state, target_state, expected, current) in [
            (
                "undo",
                "/api/v4/project/undo",
                10,
                "undoing",
                "undone",
                b"before".as_slice(),
                b"after".as_slice(),
            ),
            (
                "redo",
                "/api/v4/project/redo",
                12,
                "redoing",
                "applied",
                b"after".as_slice(),
                b"before".as_slice(),
            ),
        ] {
            turn["projectionRevision"] = json!(revision + 1);
            let command = format!("conversation-ui-{operation}-opaque-command");
            let block = turn["projection"]["fileChanges"].as_object_mut().unwrap();
            block.insert("state".into(), json!(pending_state));
            block.insert("commandId".into(), json!(command));
            if let Some(receipt) = &undo_receipt {
                block.insert("effect".into(), json!({"undoReceipt": receipt}));
            }
            let Ok(Some((quote, reference))) = prove_quote(
                &routes,
                &principal,
                1,
                conversation,
                turn_id,
                &turn,
                &command,
                revision,
                undo_receipt.as_deref(),
            )
            .await
            else {
                panic!("managed fixture must prove the pending {operation} quote");
            };
            let journal = UndoJournal::open(&data_dir, quote, &reference)
                .unwrap()
                .unwrap();
            journal.reserve(&turn["projection"]["fileChanges"]).unwrap();
            drop(journal);

            let request = || {
                crate::routes::project_workspace::handle(
                    &routes,
                    &Method::POST,
                    endpoint,
                    None,
                    &headers,
                    body.as_bytes(),
                    Some(&principal),
                    "fixture",
                )
            };
            let mut mismatched = turn.clone();
            mismatched["projection"]["fileChanges"]["count"] = json!(2);
            *store.turn.lock().unwrap() = mismatched;
            assert_eq!(request().await.unwrap().status(), StatusCode::CONFLICT);
            assert_eq!(std::fs::read(workspace.join(file)).unwrap(), current);

            *store.turn.lock().unwrap() = turn.clone();
            let response = request().await.unwrap();
            assert_eq!(response.status(), StatusCode::OK, "legacy {operation}");
            assert_eq!(std::fs::read(workspace.join(file)).unwrap(), expected);
            let settled = store.turn.lock().unwrap().clone();
            let settled_block = &settled["projection"]["fileChanges"];
            assert_eq!(settled_block["state"], target_state);
            assert_eq!(settled_block["commandId"], command);
            assert!(settled_block["effect"]["resumeRequest"].is_null());
            undo_receipt = Some(
                settled_block["effect"]["undoReceipt"]
                    .as_str()
                    .unwrap()
                    .to_owned(),
            );

            // A delayed retry can arrive after another projection update or edit.
            let mut newer_projection = settled.clone();
            newer_projection["projectionRevision"] = json!(revision + 3);
            *store.turn.lock().unwrap() = newer_projection;
            let edited = b"an unrelated edit after the command";
            std::fs::write(workspace.join(file), edited).unwrap();
            let retry = request().await.unwrap();
            assert_eq!(
                retry.status(),
                StatusCode::OK,
                "lost response to {operation}"
            );
            assert_eq!(std::fs::read(workspace.join(file)).unwrap(), edited);
            std::fs::write(workspace.join(file), expected).unwrap();
        }
    }
}
