//! Read and update the durable board of the currently bound Coordinator Attempt.

use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tofu_contracts::coordinator_board as contract;
use tofu_contracts::project_dispatch::COORDINATION_BINDING_NAMESPACE;
use tofu_storage_client::Cancellation;
use tofu_turn_lifecycle::{commitments, mailbox_progress_ops as board_ops, progress, task_history};

use super::super::{cancel::CancelToken, types::ToolRun};
use super::coordinator_report::Binding;
use super::coordinator_report_tasks::{read_index, read_keys};
use super::storage_tools::{storage_err_run, StorageToolContext};

pub(in crate::engine) const NAME: &str = "update_task_progress";

fn expand_schema(mut schema: Value) -> Value {
    if let Some(reference) = schema["$ref"]
        .as_str()
        .and_then(|reference| reference.strip_prefix('#'))
    {
        let mut target = contract::contract()
            .pointer(reference)
            .expect("board schema reference")
            .clone();
        let overrides = schema.as_object_mut().expect("schema reference");
        overrides.remove("$ref");
        target
            .as_object_mut()
            .expect("board schema object")
            .append(overrides);
        schema = target;
    }
    match &mut schema {
        Value::Object(fields) => {
            for value in fields.values_mut() {
                if value.is_object() || value.is_array() {
                    *value = expand_schema(std::mem::take(value));
                }
            }
        }
        Value::Array(items) => {
            for value in items {
                if value.is_object() || value.is_array() {
                    *value = expand_schema(std::mem::take(value));
                }
            }
        }
        _ => {}
    }
    schema
}

pub(in crate::engine) fn specification() -> &'static Value {
    static SPEC: OnceLock<Value> = OnceLock::new();
    SPEC.get_or_init(|| {
        let mut parameters = expand_schema(contract::contract()["$defs"]["progressToolCall"].clone());
        parameters["properties"].as_object_mut().expect("board tool arguments").remove("expected_revision");
        json!({
            "type": "function",
            "function": {
                "name": NAME,
                "description": "Read or update this Coordinator's durable task board. Use changes for exact-title edits, or read the complete board before replacing tasks.",
                "parameters": parameters,
            },
        })
    })
}

fn blocker_payloads() -> &'static Value {
    static PAYLOADS: OnceLock<Value> = OnceLock::new();
    PAYLOADS.get_or_init(|| {
        let mut payloads = serde_json::Map::new();
        for branch in contract::contract()["$defs"]["progressBlocker"]["oneOf"]
            .as_array()
            .expect("blocker forms")
        {
            let kind = branch["properties"]["kind"]["const"]
                .as_str()
                .expect("blocker kind");
            let required = branch["required"]
                .as_array()
                .expect("required blocker fields");
            let common = payloads.entry(kind).or_insert_with(|| {
                Value::Array(
                    required
                        .iter()
                        .filter(|field| *field != "kind")
                        .cloned()
                        .collect(),
                )
            });
            common
                .as_array_mut()
                .expect("required blocker fields")
                .retain(|field| required.contains(field));
        }
        Value::Object(payloads)
    })
}

fn reject(reason: impl Into<String>) -> ToolRun {
    ToolRun::RefusedBeforeEntry {
        reason: reason.into(),
    }
}

fn result(output: Value) -> ToolRun {
    ToolRun::Finished {
        output: output.to_string(),
        is_error: false,
    }
}

fn digest(input: &str) -> String {
    format!("{:x}", Sha256::digest(input.as_bytes()))
}

fn validate(value: &Value, schema: &Value) -> Result<(), ToolRun> {
    crate::tools_catalog::contracts::validate_schema_value(
        value,
        schema.as_object().expect("board object schema"),
        "$",
        &HashSet::new(),
        &HashSet::new(),
    )
    .map(|_| ())
    .map_err(|error| reject(error.message.clone()))
}

fn validate_progress_texts(args: &Value) -> Result<(), ToolRun> {
    let fields = [
        args.get("summary"),
        args.get("read").and_then(|read| read.get("title")),
    ];
    let removals = args["remove_titles"].as_array().into_iter().flatten();
    let row_fields = ["title", "progress", "reason"];
    let rows = ["tasks", "changes"]
        .into_iter()
        .flat_map(|field| args[field].as_array().into_iter().flatten());
    let texts = fields
        .into_iter()
        .flatten()
        .chain(removals)
        .chain(rows.flat_map(|row| row_fields.into_iter().filter_map(|field| row.get(field))));
    for text in texts.filter_map(Value::as_str) {
        if text.trim().is_empty() || text.contains(['\r', '\n']) {
            return Err(reject("Task progress text must be a nonblank single line"));
        }
    }
    Ok(())
}

pub(super) fn execute(
    ctx: &StorageToolContext<'_>,
    binding: &Binding,
    observed: &Mutex<Option<Value>>,
    checklist: &Mutex<Vec<Value>>,
    args: &Value,
    cancel: &CancelToken,
) -> ToolRun {
    match run(ctx, binding, observed, checklist, args, cancel) {
        Ok(output) => result(output),
        Err(tool_run) => tool_run,
    }
}

fn run(
    ctx: &StorageToolContext<'_>,
    binding: &Binding,
    observed: &Mutex<Option<Value>>,
    checklist: &Mutex<Vec<Value>>,
    args: &Value,
    cancel: &CancelToken,
) -> Result<Value, ToolRun> {
    ctx.verify_owner()?;
    let scope = &binding.scope;
    if scope.owner != ctx.owner_user_id || scope.coordinator_id != ctx.conversation_id {
        return Err(reject(
            "Task progress requires the current bound Coordinator Attempt",
        ));
    }
    validate(args, &specification()["function"]["parameters"])?;
    validate_progress_texts(args)?;
    let has = |field| args.get(field).is_some();
    crate::tools_catalog::contracts::check_argument_alternatives(NAME, args)
        .map_err(|error| reject(error.message.clone()))?;
    let blocker_payloads = blocker_payloads();
    board_ops::validate_board_call_rules(&json!({
        "arguments":args, "blocker_payloads":blocker_payloads,
    }))
    .map_err(|error| reject(error.message))?;

    let cancellation = Arc::new(Cancellation::new());
    let interrupt = Arc::clone(&cancellation);
    let _guard = cancel.on_cancel(move || interrupt.cancel());
    let read_request = json!({
        "namespace": contract::namespace(), "key": contract::head_key(scope, digest), "user_id": scope.owner,
    });
    let binding_request = json!({
        "namespace": COORDINATION_BINDING_NAMESPACE,
        "key": format!("{}:{}", scope.owner, digest(&scope.project_path)), "user_id": scope.owner,
    });
    let query = |payload: &Value| {
        ctx.client
            .query_with_wait(
                "record.get",
                payload.as_object(),
                None,
                Some(&cancellation),
                false,
            )
            .map_err(|error| storage_err_run(NAME, error))
    };
    let verify_binding = || {
        let current = query(&binding_request)?;
        if !scope.matches_binding(&current["value"], current["version"].as_u64().unwrap_or(0)) {
            return Err(reject(contract::CONFLICT));
        }
        Ok(())
    };
    let mut observed = observed.lock().unwrap_or_else(|error| error.into_inner());
    verify_binding()?;
    let record = query(&read_request)?;
    let head = if record["value"]["scope"] == json!(scope) {
        &record["value"]
    } else {
        &Value::Null
    };
    let old_board = &head["board"];
    if let Some(read) = args.get("read") {
        verify_binding()?;
        if read.get("title").is_none() {
            *observed = Some(old_board.clone());
        }
        if old_board.is_null() {
            return Ok(json!({"summary":null, "tasks":[], "taskKeys":[]}));
        }
        let keys = head["taskKeys"].as_array().cloned().unwrap_or_else(|| {
            old_board["tasks"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|task| task["title"].as_str())
                .map(|title| json!(task_history::title_key(title)))
                .collect()
        });
        let mut view = board_ops::filter_board_for_coordinator(&json!({
            "board":old_board, "keys":keys, "title":read["title"],
        }));
        view.as_object_mut()
            .expect("board view object")
            .remove("revision");
        return Ok(view);
    }

    if has("tasks") {
        let revision_matched = args
            .get("expectedBoardRevision")
            .and_then(Value::as_u64)
            .is_some_and(|expected| {
                old_board
                    .get("revision")
                    .and_then(Value::as_u64)
                    .is_some_and(|current| current == expected)
            });
        if !old_board.is_null() && !revision_matched && observed.as_ref() != Some(old_board) {
            return Err(reject(contract::CONFLICT));
        }
        progress::check_replacement_removals(head, args).map_err(|error| reject(error.message))?;
    } else if let Some(before) = observed.as_ref() {
        progress::check_board_patch_conflict(before, old_board, args)
            .map_err(|error| reject(error.message))?;
    }
    let mut board =
        progress::board_from_update(old_board, args).map_err(|error| reject(error.message))?;
    static BOARD_SCHEMA: OnceLock<Value> = OnceLock::new();
    let schema = BOARD_SCHEMA
        .get_or_init(|| expand_schema(contract::contract()["$defs"]["progressRequest"].clone()));
    validate(&board, schema)?;
    let tasks = board["tasks"].as_array().expect("board tasks verified");
    progress::check_task_reasons(tasks).map_err(|error| reject(error.message))?;
    let checks = board_ops::plan_check_blockers(&json!({
        "tasks":tasks, "previous":old_board["tasks"],
        "blocker_payloads":blocker_payloads, "pending_help":progress::pending_help(),
    }))
    .map_err(|error| reject(error.message))?;
    if let Some(check_list) = checks.as_array() {
        for check in check_list {
            let Some(aid) = check
                .get("assignment_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return Err(reject(
                    "Assignment blockers require a verified current project assignment",
                ));
            };
            let kind = check.get("kind").and_then(Value::as_str).unwrap_or("");
            let expected_rev = check.get("revision").and_then(Value::as_u64);
            let norm_project =
                super::coordination_runtime::normalize_project_path(&binding.scope.project_path);

            let mut verified = false;
            // 1. Check canonical `project.worker.assignment.v1`.
            if let Ok(Some((_, doc, ver))) =
                super::coordination_runtime::find_assignment(ctx.client, binding.scope.owner, aid)
            {
                let doc_project = super::coordination_runtime::normalize_project_path(
                    doc["project_path"].as_str().unwrap_or(""),
                );
                if doc_project == norm_project {
                    let rev_ok = match (kind, expected_rev) {
                        ("blocked_by_dependency", Some(exp)) => {
                            let stored_rev = doc
                                .get("revision")
                                .and_then(Value::as_u64)
                                .or(ver)
                                .unwrap_or(1);
                            exp == stored_rev
                        }
                        _ => true,
                    };
                    if rev_ok {
                        verified = true;
                    }
                }
            }
            // 2. Check canonical `project.dispatch` (`assignments` and `task_nodes` collections).
            if !verified {
                if let Ok(row) = super::coordination_runtime::project_dispatch_get(
                    ctx.client,
                    binding.scope.owner,
                    &binding.scope.project_path,
                    "assignments",
                    aid,
                ) {
                    if row.get("value").is_some_and(Value::is_object) {
                        let rev_ok = match (kind, expected_rev) {
                            ("blocked_by_dependency", Some(exp)) => {
                                let stored_rev = row["value"]
                                    .pointer("/record/revision")
                                    .or_else(|| row["value"].get("revision"))
                                    .or_else(|| row.get("version"))
                                    .and_then(Value::as_u64)
                                    .unwrap_or(0);
                                exp == stored_rev
                            }
                            _ => true,
                        };
                        if rev_ok {
                            verified = true;
                        }
                    }
                }
            }
            if !verified {
                if let Ok(row) = super::coordination_runtime::project_dispatch_get(
                    ctx.client,
                    binding.scope.owner,
                    &binding.scope.project_path,
                    "task_nodes",
                    aid,
                ) {
                    if row.get("value").is_some_and(Value::is_object) {
                        let rev_ok = match (kind, expected_rev) {
                            ("blocked_by_dependency", Some(exp)) => {
                                let stored_rev = row["value"]
                                    .get("dagRevision")
                                    .or_else(|| row["value"].get("dag_revision"))
                                    .or_else(|| row.get("version"))
                                    .and_then(Value::as_u64)
                                    .unwrap_or(0);
                                exp == stored_rev
                            }
                            _ => true,
                        };
                        if rev_ok {
                            verified = true;
                        }
                    }
                }
            }
            if !verified {
                return Err(reject(
                    "Assignment blockers require a verified current project assignment",
                ));
            }
        }
    }
    if board["summary"] == old_board["summary"] && board["tasks"] == old_board["tasks"] {
        adopt(checklist, old_board);
        return Ok(receipt(false, old_board));
    }

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    let updated = now.max(
        old_board["updatedAt"]
            .as_u64()
            .unwrap_or(0)
            .checked_add(1)
            .ok_or_else(|| reject(contract::CONFLICT))?,
    );
    let revision = old_board["revision"]
        .as_u64()
        .unwrap_or(0)
        .checked_add(1)
        .ok_or_else(|| reject(contract::CONFLICT))?;
    commitments::check_commitments(old_board, &board, updated as f64 / 1000.0)
        .map_err(|error| reject(error.message))?;
    let next_commitments =
        commitments::merge_commitments(old_board, &board, &head["commitments"], updated as i64)
            .map_err(|error| reject(error.message))?;
    if !binding.accepts_board_deadlines
        && next_commitments.iter().any(|next| {
            next["state"] == "open"
                && !head["commitments"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|old| {
                        old["title"] == next["title"]
                            && old["dueAt"] == next["dueAt"]
                            && old["state"] == "open"
                    })
        })
    {
        return Err(reject(
            "New or rescheduled task deadlines require a Coordinator deadline scheduler",
        ));
    }

    board["revision"] = json!(revision);
    board["updatedAt"] = json!(updated);
    let (previous_keys, indexed): (Vec<String>, BTreeMap<_, _>) = if old_board.is_null() {
        (Vec::new(), BTreeMap::new())
    } else {
        let keys: Vec<String> = serde_json::from_value(head["taskKeys"].clone()).map_err(|_| {
            reject("The retained board needs its task history restored before it can be edited")
        })?;
        let count = old_board["tasks"].as_array().map_or(0, Vec::len);
        if keys.len() != count {
            return Err(reject(
                "The retained board has inconsistent task identities",
            ));
        }
        // Fast path: when every task on the updated board already matched an
        // existing board key (status/progress edits, removals, or single-edit
        // renames), point-read only the active `keys` instead of paginating the
        // entire historical task archive. Only genuinely new/returning titles
        // require scanning full history for returning-key resolution.
        let matched = task_history::plan_transition_match_existing(old_board, &keys, &board);
        let mut indexed = if matched.iter().all(Option::is_some) {
            read_keys(ctx, scope, &keys, &cancellation)
                .map_err(|error| storage_err_run(NAME, error))?
        } else {
            read_index(ctx, scope, &cancellation).map_err(|error| storage_err_run(NAME, error))?
        };
        for entry in
            contract::history_delta(head, scope).ok_or_else(|| reject(contract::CONFLICT))?
        {
            let key = entry["key"].as_str().expect("validated history key");
            if !task_history::is_indexed(indexed.get(key), entry) {
                indexed.insert(key.to_owned(), entry.clone());
            }
        }
        if !keys.iter().all(|key| indexed.contains_key(key)) {
            return Err(reject("The retained board has missing task history"));
        }
        (keys, indexed)
    };
    let mut indexed: serde_json::Map<String, Value> = indexed.into_iter().collect();
    let keys =
        task_history::plan_transition_in_memory(old_board, &previous_keys, &board, &indexed, true);
    let changed = task_history::apply_board(
        &mut indexed,
        &json!(scope),
        old_board,
        &previous_keys,
        &board,
        &keys,
        None,
    )
    .map_err(|error| reject(error.message))?;
    let mut delta: Vec<_> = changed.iter().map(|key| indexed[key].clone()).collect();
    delta.sort_by(|left, right| left["key"].as_str().cmp(&right["key"].as_str()));
    let mut next_head = json!({
        "scope":scope, "board":board, "taskKeys":keys, "historyDelta":delta, "commitments":next_commitments,
    });
    if let Some(translation) = head.get("translation") {
        next_head["translation"] = translation.clone();
    }
    let expected_version = record["version"].as_u64().unwrap_or(0);
    let write = contract::Write {
        scope: scope.clone(),
        turn_id: binding.turn_id.clone(),
        attempt_id: binding.attempt_id.clone(),
        task_id: ctx.task_id.to_owned(),
        worker_claim: binding.worker_claim.clone(),
        expected_version,
        head: next_head,
    };
    let payload = json!({
        "namespace":contract::namespace(), "key":read_request["key"], "user_id":scope.owner,
        "expected_version":expected_version, (contract::WRITE):write,
    });
    if cancel.is_cancelled() {
        return Err(ToolRun::Cancelled { entered: false });
    }
    let command_id = ctx.cmd_id("update-task-progress");
    let committed =
        match ctx
            .client
            .command("record.put", payload.as_object(), Some(&command_id), None)
        {
            Ok(committed) => committed,
            Err(error) if error.is_transient() && !error.request_not_dispatched => {
                return Err(ToolRun::LostAfterEntry {
                    detail: format!("Task board receipt unavailable: {}", error.message),
                });
            }
            Err(error) => return Err(storage_err_run(NAME, error)),
        };
    if committed["version"].as_u64() != expected_version.checked_add(1)
        || committed["key"] != read_request["key"]
    {
        return Err(ToolRun::LostAfterEntry {
            detail: "Invalid task board commit receipt".into(),
        });
    }
    if has("tasks") || observed.as_ref() == Some(old_board) {
        *observed = Some(board.clone());
    }
    adopt(checklist, &board);
    Ok(receipt(true, &board))
}

fn adopt(checklist: &Mutex<Vec<Value>>, board: &Value) {
    let plan = progress::plan_from_board(board);
    *checklist.lock().unwrap_or_else(|error| error.into_inner()) =
        plan["todos"].as_array().cloned().unwrap_or_default();
}

fn receipt(changed: bool, board: &Value) -> Value {
    let mut plan = progress::plan_from_board(board);
    plan["boardRef"] = json!({"tool":NAME});
    json!({
        "changed":changed, "task_count":board["tasks"].as_array().map_or(0, Vec::len),
        "plan":crate::tools_catalog::todo::render_todo_snapshot(&plan, "Progress"),
        "next_step":"Shown to the human above this chat and kept as your checklist.",
    })
}
