//! Resolve optional Coordinator report titles from the owned committed board.
//! The existing tool receipt carries the resulting task references.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::{json, Value};
use tofu_contracts::coordinator_report::ReportScope;
use tofu_storage_client::{Cancellation, StorageError, StorageResult};
use tofu_turn_lifecycle::task_history::{
    committed_history_records, progress_head_key, resolve_report_tasks_pure, scope_prefix,
    HISTORY_RECORD_PAGE_SIZE,
};

use super::super::cancel::CancelToken;
use super::storage_tools::StorageToolContext;

pub(super) use tofu_contracts::coordinator_board::contract as project_contract;

pub(super) fn enrich_receipt(
    ctx: &StorageToolContext<'_>,
    scope: &ReportScope,
    argument: Option<&Value>,
    cancel: &CancelToken,
    receipt: &mut Value,
) {
    let Some(argument) = argument else { return };
    let titles: Vec<_> = argument
        .as_array()
        .map_or_else(|| std::slice::from_ref(argument), Vec::as_slice)
        .iter()
        .filter_map(Value::as_str)
        .filter(|title| !title.trim().is_empty())
        .map(str::to_owned)
        .collect();
    if titles.is_empty() {
        return;
    }
    let cancellation = Arc::new(Cancellation::new());
    let interrupt = Arc::clone(&cancellation);
    let _guard = cancel.on_cancel(move || interrupt.cancel());
    let known = read_owned_board(ctx, scope, &cancellation);
    let note = if known.is_err() {
        "The report was published. Task history could not be read."
    } else {
        "The report was published. These titles did not match the board or its task history."
    };
    let (tasks, unlinked) = resolve_report_tasks_pure(&known.unwrap_or_default(), &titles);
    if !tasks.is_empty() {
        receipt["tasks"] = json!(tasks);
    }
    if !unlinked.is_empty() {
        receipt["unlinked_tasks"] = json!(unlinked);
        receipt["unlinked_note"] = json!(note);
    }
}

fn invalid_history() -> StorageError {
    StorageError::new(
        "database_integrity",
        "Invalid committed Coordinator task history",
    )
}

fn read_owned_board(
    ctx: &StorageToolContext<'_>,
    scope: &ReportScope,
    cancellation: &Cancellation,
) -> StorageResult<Vec<Value>> {
    let policy = &project_contract()["taskProgress"];
    let head_request = json!({
        "namespace":policy["namespace"],
        "key":progress_head_key(scope.owner, &scope.project_path), "user_id":scope.owner,
    });
    let read_head = || {
        ctx.client.query_with_wait(
            "record.get",
            head_request.as_object(),
            None,
            Some(cancellation),
            false,
        )
    };
    let original = read_head()?;
    let Some(head) = original["value"].as_object().filter(|head| {
        head.get("scope").is_some_and(|found| {
            found["owner"] == scope.owner
                && found["projectPath"] == scope.project_path
                && found["coordinatorId"] == scope.coordinator_id
                && found["bindingRevision"] == scope.binding_revision
        })
    }) else {
        return Ok(Vec::new());
    };
    let indexed = if head.get("taskKeys").is_some_and(Value::is_array) {
        let indexed = read_index(ctx, scope, cancellation)?;
        if read_head()? != original {
            return Err(StorageError::new(
                "database_conflict",
                "Coordinator task board changed",
            ));
        }
        indexed
    } else {
        BTreeMap::new()
    };
    Ok(committed_history_records(head, indexed, None)
        .into_iter()
        .filter_map(|(record, task)| {
            let key = record["key"].as_str().filter(|key| {
                key.len() == 32
                    && key
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            })?;
            let title = task
                .and_then(|task| task.get("title"))
                .unwrap_or(&record["title"])
                .as_str()
                .filter(|title| !title.trim().is_empty())?;
            Some(json!({
                "key":key, "title":title, "onBoard":task.is_some(),
                "formerTitles":record["formerTitles"], "changedAt":record["changedAt"],
            }))
        })
        .collect())
}

pub(super) fn read_keys(
    ctx: &StorageToolContext<'_>,
    scope: &ReportScope,
    task_keys: &[String],
    cancellation: &Cancellation,
) -> StorageResult<BTreeMap<String, Value>> {
    let mut indexed = BTreeMap::new();
    let expected_scope = json!(scope);
    let prefix = scope_prefix(&expected_scope);
    let namespace = &project_contract()["taskProgress"]["historyNamespace"];
    for task_key in task_keys {
        if indexed.contains_key(task_key) {
            continue;
        }
        let full_key = format!("{prefix}{task_key}");
        let req = json!({
            "namespace": namespace,
            "key": full_key,
            "user_id": scope.owner,
        });
        let row = ctx.client.query_with_wait(
            "record.get",
            req.as_object(),
            None,
            Some(cancellation),
            false,
        )?;
        if row.is_null() {
            continue;
        }
        let record = &row["value"];
        if record["key"] != *task_key || record["scope"] != expected_scope {
            return Err(invalid_history());
        }
        indexed.insert(task_key.clone(), record.clone());
    }
    Ok(indexed)
}

pub(super) fn read_index(
    ctx: &StorageToolContext<'_>,
    scope: &ReportScope,
    cancellation: &Cancellation,
) -> StorageResult<BTreeMap<String, Value>> {
    let mut indexed = BTreeMap::new();
    let expected_scope = json!(scope);
    let prefix = scope_prefix(&expected_scope);
    let mut after = String::new();
    loop {
        let mut history_request = json!({
            "namespace":project_contract()["taskProgress"]["historyNamespace"], "prefix":prefix,
            "user_id":scope.owner, "limit":HISTORY_RECORD_PAGE_SIZE,
        });
        if !after.is_empty() {
            history_request["after_key"] = json!(after);
        }
        let page = ctx.client.query_with_wait(
            "record.list",
            history_request.as_object(),
            None,
            Some(cancellation),
            false,
        )?;
        let rows = page.as_array().ok_or_else(invalid_history)?;
        for row in rows {
            let key = row["key"]
                .as_str()
                .filter(|key| *key > after.as_str())
                .ok_or_else(invalid_history)?;
            let task_key = key.strip_prefix(&prefix).ok_or_else(invalid_history)?;
            let record = &row["value"];
            if record["key"] != task_key || record["scope"] != expected_scope {
                return Err(invalid_history());
            }
            after.clear();
            after.push_str(key);
            indexed.insert(task_key.to_owned(), record.clone());
        }
        if rows.len() < HISTORY_RECORD_PAGE_SIZE {
            return Ok(indexed);
        }
    }
}
