//! Read and update the durable board of the currently bound Coordinator Attempt.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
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

fn expand_schema(schema: &Value) -> Value {
    crate::schema::inline_schema_defs_with_root(schema, contract::contract())
}

pub(in crate::engine) fn specification() -> &'static Value {
    static SPEC: OnceLock<Value> = OnceLock::new();
    SPEC.get_or_init(|| {
        let mut parameters = expand_schema(&contract::contract()["$defs"]["progressToolCall"]);
        if let Some(props) = parameters
            .get_mut("properties")
            .and_then(Value::as_object_mut)
        {
            props.remove("expected_revision");
        }
        json!({
            "type": "function",
            "function": {
                "name": NAME,
                "description": "Read or update the Coordinator task board: changes exact-title edits; remove_titles drops obsolete rows; prune_terminal=true archives terminal rows; prune_orphaned_dispatches/prune_limits turn dead dispatches or unavailable limits into cancelled+reason rows (next prune archives); read={} before replacing tasks. Open rows need evidence or reason to leave.",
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
    let row_fields = ["title", "progress", "reason", "evidence"];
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
    data_root: Option<&std::path::Path>,
    observed: &Mutex<Option<Value>>,
    checklist: &Mutex<Vec<Value>>,
    args: &Value,
    cancel: &CancelToken,
) -> ToolRun {
    match run(ctx, binding, data_root, observed, checklist, args, cancel) {
        Ok(output) => result(output),
        Err(tool_run) => tool_run,
    }
}

fn lookup_assignment_cached(
    client: &tofu_storage_client::StorageV2Client,
    owner: u64,
    id: &str,
    cache: &mut HashMap<String, Option<Value>>,
) -> Result<Option<Value>, String> {
    if let Some(cached) = cache.get(id) {
        return Ok(cached.clone());
    }
    let found = super::coordination_runtime::find_assignment(client, owner, id)?;
    let doc = found.map(|(key, doc, _)| {
        if key != id {
            cache.insert(key, Some(doc.clone()));
        }
        if let Some(aid) = doc
            .get("assignment_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && *s != id)
        {
            cache.insert(aid.to_owned(), Some(doc.clone()));
        }
        doc
    });
    cache.insert(id.to_owned(), doc.clone());
    Ok(doc)
}

fn collect_orphaned_active_dispatch_ids(
    ctx: &StorageToolContext<'_>,
    scope: &tofu_contracts::coordinator_report::ReportScope,
    old_board: &Value,
) -> HashSet<String> {
    let mut candidate_ids: BTreeSet<String> = BTreeSet::new();
    if let Some(tasks) = old_board.get("tasks").and_then(Value::as_array) {
        for task in tasks {
            let status = task.get("status").and_then(Value::as_str).unwrap_or("");
            if !matches!(status, "pending" | "in_progress") {
                continue;
            }
            if task.pointer("/blocker/kind").and_then(Value::as_str) == Some("active_dispatch") {
                if let Some(aid) = task
                    .pointer("/blocker/assignmentId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    candidate_ids.insert(aid.to_owned());
                }
            }
        }
    }
    if candidate_ids.is_empty() {
        return HashSet::new();
    }

    let (jobs_available, live_tasks, live_convs) =
        match super::coordination_runtime::list_active_conversation_jobs(
            ctx.client,
            scope.owner,
            None,
        ) {
            Ok(jobs) => {
                let mut tasks_set = HashSet::new();
                let mut convs_set = HashSet::new();
                for job in &jobs {
                    if let Some(tid) = super::coordination_runtime::job_task_id(job) {
                        tasks_set.insert(tid.to_owned());
                    }
                    if let Some(cid) = super::coordination_runtime::job_conversation_id(job) {
                        convs_set.insert(cid.to_owned());
                    }
                }
                (true, tasks_set, convs_set)
            }
            Err(_) => (false, HashSet::new(), HashSet::new()),
        };

    let norm_project = super::coordination_runtime::normalize_project_path(&scope.project_path);
    let mut assignment_cache: HashMap<String, Option<Value>> = HashMap::new();
    let mut orphaned = HashSet::new();

    for aid in candidate_ids {
        // 1. Check canonical `project.worker.assignment.v1` (fail closed on storage errors).
        let assignment_doc = match lookup_assignment_cached(
            ctx.client,
            scope.owner,
            &aid,
            &mut assignment_cache,
        ) {
            Ok(doc) => doc,
            Err(err) => {
                eprintln!(
                    "collect_orphaned_active_dispatch_ids: skipping assignment={aid}; find_assignment failed: {err}"
                );
                continue;
            }
        };
        if let Some(doc) = assignment_doc {
            let doc_project = super::coordination_runtime::normalize_project_path(
                doc["project_path"].as_str().unwrap_or(""),
            );
            if doc_project == norm_project
                || doc["parent_conversation_id"].as_str() == Some(scope.coordinator_id.as_str())
            {
                let status = doc["status"].as_str().unwrap_or("");
                if matches!(
                    status,
                    "completed"
                        | "done"
                        | "failed"
                        | "cancelled"
                        | "aborted"
                        | "revoked"
                        | "rejected"
                ) {
                    orphaned.insert(aid);
                    continue;
                }
                let worker_conv = doc["worker_conversation_id"].as_str().unwrap_or("");
                let task_id = doc["task_id"].as_str().unwrap_or("");
                let attempt_id = doc["attempt_id"].as_str().unwrap_or("");
                let derived_task = if task_id.is_empty() && !attempt_id.is_empty() {
                    format!("conversation-attempt:{attempt_id}")
                } else {
                    task_id.to_owned()
                };
                let is_live = (!derived_task.is_empty() && live_tasks.contains(&derived_task))
                    || (!worker_conv.is_empty() && live_convs.contains(worker_conv));
                if is_live || !jobs_available {
                    continue;
                }
                // Fail-closed check for a queued turn waiting to drain on `worker_conv`.
                match super::coordination_runtime::has_queued_turn_or_skip(
                    ctx.client,
                    scope.owner,
                    worker_conv,
                ) {
                    Ok(true) => continue,
                    Ok(false) => {}
                    Err(err) => {
                        eprintln!(
                            "collect_orphaned_active_dispatch_ids: skipping assignment={aid} conv={worker_conv}; queue.list failed: {err}"
                        );
                        continue;
                    }
                }
                if status == "waiting_dependencies" {
                    // Keep waiting_dependencies if any prerequisite assignment is still live
                    // or cannot be read (fail closed on transient storage errors).
                    let mut keep_waiting = false;
                    if let Some(deps) = doc.get("waiting_on").and_then(Value::as_array) {
                        for dep_id in deps
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            match lookup_assignment_cached(
                                ctx.client,
                                scope.owner,
                                dep_id,
                                &mut assignment_cache,
                            ) {
                                Ok(Some(dep_doc)) => {
                                    let dconv =
                                        dep_doc["worker_conversation_id"].as_str().unwrap_or("");
                                    let dtask = dep_doc["task_id"].as_str().unwrap_or("");
                                    let datt = dep_doc["attempt_id"].as_str().unwrap_or("");
                                    let dderived = if dtask.is_empty() && !datt.is_empty() {
                                        format!("conversation-attempt:{datt}")
                                    } else {
                                        dtask.to_owned()
                                    };
                                    if (!dderived.is_empty() && live_tasks.contains(&dderived))
                                        || (!dconv.is_empty() && live_convs.contains(dconv))
                                    {
                                        keep_waiting = true;
                                        break;
                                    }
                                }
                                Ok(None) => {}
                                Err(err) => {
                                    eprintln!(
                                        "collect_orphaned_active_dispatch_ids: skipping waiting assignment={aid} dep={dep_id}; find_assignment failed: {err}"
                                    );
                                    keep_waiting = true;
                                    break;
                                }
                            }
                        }
                    }
                    if keep_waiting {
                        continue;
                    }
                }
                orphaned.insert(aid);
                continue;
            }
        }

        // 2. Check canonical `project.dispatch` (`assignments` and `task_nodes` collections).
        match super::coordination_runtime::project_dispatch_get(
            ctx.client,
            scope.owner,
            &scope.project_path,
            "assignments",
            &aid,
        ) {
            Ok(row) => {
                if let Some(val) = row.get("value").filter(|v| v.is_object()) {
                    if val.pointer("/grant/revoked").and_then(Value::as_bool) == Some(true)
                        || val.get("canonicalDelivery").and_then(Value::as_bool) == Some(true)
                    {
                        orphaned.insert(aid);
                        continue;
                    }
                    let recipient = val
                        .pointer("/request/recipientId")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let attempt_id = val
                        .pointer("/execution/attemptId")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let task_id = if attempt_id.is_empty() {
                        String::new()
                    } else {
                        format!("conversation-attempt:{attempt_id}")
                    };
                    let is_live = (!task_id.is_empty() && live_tasks.contains(&task_id))
                        || (!recipient.is_empty() && live_convs.contains(recipient));
                    if is_live || !jobs_available {
                        continue;
                    }
                    orphaned.insert(aid);
                    continue;
                }
            }
            Err(err) => {
                eprintln!(
                    "collect_orphaned_active_dispatch_ids: skipping assignment={aid}; project.dispatch.get(assignments) failed: {err}"
                );
                continue;
            }
        }
        match super::coordination_runtime::project_dispatch_get(
            ctx.client,
            scope.owner,
            &scope.project_path,
            "task_nodes",
            &aid,
        ) {
            Ok(row) => {
                if let Some(val) = row.get("value").filter(|v| v.is_object()) {
                    let st = val.get("status").and_then(Value::as_str).unwrap_or("");
                    if matches!(
                        st,
                        "completed" | "done" | "failed" | "cancelled" | "aborted" | "revoked"
                    ) {
                        orphaned.insert(aid);
                        continue;
                    }
                    let worker_conv = val
                        .get("workerConversationId")
                        .or_else(|| val.get("worker_conversation_id"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let is_live = !worker_conv.is_empty() && live_convs.contains(worker_conv);
                    if is_live || !jobs_available {
                        continue;
                    }
                    orphaned.insert(aid);
                    continue;
                }
            }
            Err(err) => {
                eprintln!(
                    "collect_orphaned_active_dispatch_ids: skipping assignment={aid}; project.dispatch.get(task_nodes) failed: {err}"
                );
                continue;
            }
        }

        // 3. Verified missing from both `project.worker.assignment.v1` and `project.dispatch`.
        orphaned.insert(aid);
    }

    orphaned
}

fn run(
    ctx: &StorageToolContext<'_>,
    binding: &Binding,
    data_root: Option<&std::path::Path>,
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
    let orphaned_ids = if args
        .get("prune_orphaned_dispatches")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        Some(collect_orphaned_active_dispatch_ids(ctx, scope, old_board))
    } else {
        None
    };
    let (mut board, patch_summary) =
        progress::board_from_update_with_orphans(old_board, args, orphaned_ids.as_ref())
            .map_err(|error| reject(error.message))?;
    static BOARD_SCHEMA: OnceLock<Value> = OnceLock::new();
    let schema = BOARD_SCHEMA
        .get_or_init(|| expand_schema(&contract::contract()["$defs"]["progressRequest"]));
    validate(&board, schema)?;
    let Some(tasks) = board["tasks"].as_array() else {
        return Err(reject("board tasks must be a JSON array"));
    };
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
                let task_title = check.get("title").and_then(Value::as_str).unwrap_or("");
                return Err(reject(format!(
                    "Assignment blockers require a verified current project assignment (task '{task_title}', assignment '{aid}')"
                )));
            }
        }
    }
    if board["summary"] == old_board["summary"] && board["tasks"] == old_board["tasks"] {
        adopt(checklist, old_board);
        return Ok(receipt(false, old_board, &patch_summary));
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
            let Some(key) = entry["key"].as_str() else {
                return Err(reject("The retained board has an invalid task history key"));
            };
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
    let old_updated_at = old_board["updatedAt"].as_u64().unwrap_or(0);
    let terminal_transition = board_has_open_task(old_board)
        && board["tasks"]
            .as_array()
            .is_some_and(|tasks| !tasks.is_empty())
        && !board_has_open_task(&board);
    if terminal_transition {
        let _ = super::coordination_runtime::emit_board_terminal_owner_attention(
            ctx.client,
            scope,
            &board,
            old_updated_at,
            data_root,
        );
    }
    adopt(checklist, &board);
    Ok(receipt(true, &board, &patch_summary))
}

fn board_has_open_task(board: &Value) -> bool {
    board["tasks"].as_array().into_iter().flatten().any(|task| {
        matches!(
            task["status"].as_str().unwrap_or(""),
            "pending" | "in_progress"
        )
    })
}

fn adopt(checklist: &Mutex<Vec<Value>>, board: &Value) {
    let plan = progress::plan_from_board(board);
    *checklist.lock().unwrap_or_else(|error| error.into_inner()) =
        plan["todos"].as_array().cloned().unwrap_or_default();
}

fn receipt(changed: bool, board: &Value, patch_summary: &progress::BoardPatchSummary) -> Value {
    let mut plan = progress::plan_from_board(board);
    plan["boardRef"] = json!({"tool":NAME});
    let mut out = json!({
        "changed":changed, "task_count":board["tasks"].as_array().map_or(0, Vec::len),
        "plan":crate::tools_catalog::todo::render_todo_snapshot(&plan, "Progress"),
        "next_step":"Shown to the human above this chat and kept as your checklist.",
    });
    let has_prune_summary = !patch_summary.removed_titles.is_empty()
        || patch_summary.pruned_terminal > 0
        || patch_summary.cancelled_orphaned > 0
        || patch_summary.cancelled_limits > 0;
    if has_prune_summary {
        // pruned_count counts rows archived off the board (removed_titles.len());
        // in-place cancelled conversions stay on the board and are reported
        // separately through cancelled_orphaned / cancelled_limits.
        out["pruned_count"] = json!(patch_summary.removed_titles.len());
        out["pruned_terminal"] = json!(patch_summary.pruned_terminal);
        out["cancelled_orphaned"] = json!(patch_summary.cancelled_orphaned);
        out["cancelled_limits"] = json!(patch_summary.cancelled_limits);
        out["removed_titles"] = json!(patch_summary.removed_titles);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::io::{BufRead, BufReader, PipeWriter};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread::{self, JoinHandle};
    use tofu_db::daemon::{serve_supervised, DaemonConfig};
    use tofu_db::engine::Engine;
    use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

    use super::super::coordination_runtime::{
        binding_key, enqueue_live_turn, normalize_project_path, record_put,
        COORDINATION_BINDING_NAMESPACE, WORKER_ASSIGNMENT_NAMESPACE,
    };
    use super::super::tool_role_policy::SessionRole;
    use super::super::ProductionToolPort;
    use crate::engine::ports::ToolPort;
    use crate::engine::types::ToolCall;

    const TENANT_ID: u64 = 1;
    const AUTH_SECRET: &[u8] = b"coordinator-board-hygiene-test-secret-01234";
    static SEQ: AtomicU64 = AtomicU64::new(1);

    struct TestDb {
        _root: PathBuf,
        lease: Option<PipeWriter>,
        worker: Option<JoinHandle<()>>,
        port: u16,
        owner: u64,
    }

    impl TestDb {
        fn start(label: &str, owner: u64) -> Self {
            let id = SEQ.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir().join(format!(
                "tofu-coord-board-{label}-{}-{id}",
                std::process::id()
            ));
            let db_dir = root.join("db");
            std::fs::create_dir_all(&db_dir).unwrap();
            drop(Engine::initialize(&db_dir).unwrap());
            let config =
                DaemonConfig::new(&db_dir, owner, Some(TENANT_ID), &mut AUTH_SECRET.to_vec())
                    .unwrap();
            let (reader, lease) = std::io::pipe().unwrap();
            let (ready, mut writer) = std::io::pipe().unwrap();
            let worker = thread::spawn(move || {
                serve_supervised(config, reader, &mut writer).unwrap();
            });
            let mut line = String::new();
            BufReader::new(ready).read_line(&mut line).unwrap();
            let readiness: Value = serde_json::from_str(&line).unwrap();
            Self {
                _root: root,
                lease: Some(lease),
                worker: Some(worker),
                port: readiness["port"].as_u64().unwrap() as u16,
                owner,
            }
        }

        fn client(&self) -> Arc<StorageV2Client> {
            let client = Arc::new(
                StorageV2Client::new(ClientConfig::new(
                    "127.0.0.1",
                    self.port,
                    AUTH_SECRET,
                    self.owner,
                    Some(TENANT_ID),
                ))
                .unwrap(),
            );
            client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
            client
        }
    }

    impl Drop for TestDb {
        fn drop(&mut self) {
            self.lease.take();
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
        }
    }

    fn create_conv(client: &StorageV2Client, owner: u64, conv_id: &str, project_path: &str) {
        let now_ms = 1_750_000_000_000u64;
        client
            .command(
                "conversation.create",
                json!({
                    "conv_id": conv_id,
                    "user_id": owner,
                    "title": format!("Test {conv_id}"),
                    "created_at": now_ms,
                    "updated_at": now_ms,
                    "settings": {
                        "model": "test-model",
                        "projectPath": project_path,
                    },
                })
                .as_object(),
                Some(&format!("create:{conv_id}")),
                None,
            )
            .unwrap();
    }

    fn start_live_attempt(
        client: &StorageV2Client,
        owner: u64,
        conv_id: &str,
        project_path: &str,
        worker_id: &str,
    ) -> (String, String, String, u64) {
        let mut cfg = serde_json::Map::new();
        cfg.insert("model".into(), json!("test-model"));
        cfg.insert("projectPath".into(), json!(project_path));
        enqueue_live_turn(
            client,
            owner,
            conv_id,
            "Run hygiene check",
            "virtual_user",
            cfg,
            None,
            None,
            false,
            false,
            &format!("enqueue:{conv_id}"),
        )
        .unwrap();
        let turns = client
            .query(
                "turn.list",
                json!({"conversation_id": conv_id, "user_id": owner, "include_projection": false})
                    .as_object(),
                None,
                None,
            )
            .unwrap();
        let reply = turns
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["kind"] == json!("reply"))
            .unwrap();
        let turn_id = reply["turnId"].as_str().unwrap().to_owned();
        let attempt_id = reply["currentAttemptId"].as_str().unwrap().to_owned();
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let mut claimed = None;
        for round in 0..8 {
            let claim = client
                .command(
                    "worker_job.claim_next",
                    json!({
                        "user_id": owner,
                        "task_kinds": ["conversation-attempt"],
                        "worker_id": worker_id,
                        "lease_ms": 300_000,
                        "now_ms": now_ms + round,
                    })
                    .as_object(),
                    Some(&format!("claim:{conv_id}:{round}")),
                    None,
                )
                .unwrap();
            if claim["payload"]["conversationId"] == json!(conv_id) {
                claimed = Some(claim);
                break;
            }
        }
        let claim = claimed.expect("claimed worker job");
        let task_id = claim["taskId"].as_str().unwrap().to_owned();
        let fence = claim["fencingToken"].as_u64().unwrap();
        client
            .command(
                "turn.attempt.start",
                json!({
                    "user_id": owner,
                    "attempt_id": attempt_id,
                    "task_id": task_id,
                    "worker_claim": {"worker_id": worker_id, "fencing_token": fence},
                })
                .as_object(),
                Some(&format!("start:{conv_id}")),
                None,
            )
            .unwrap();
        (turn_id, attempt_id, task_id, fence)
    }

    fn call_board(port: &ProductionToolPort, args: Value) -> (bool, Value) {
        let call = ToolCall {
            id: format!("call-{}", SEQ.fetch_add(1, Ordering::Relaxed)),
            name: NAME.to_owned(),
            arguments: args.to_string(),
        };
        let cancel = CancelToken::new();
        match port.run(&call, &cancel) {
            ToolRun::Finished { output, is_error } => (
                is_error,
                serde_json::from_str(&output).unwrap_or_else(|_| json!({ "raw": output })),
            ),
            ToolRun::RefusedBeforeEntry { reason } => (true, json!({ "refused": reason })),
            other => panic!("unexpected ToolRun: {other:?}"),
        }
    }

    #[test]
    fn coordinator_board_patch_remove_prune_terminal_and_orphans_on_350_task_board() {
        let owner = 501u64;
        let db = TestDb::start("hygiene-350", owner);
        let client = db.client();
        let proj_dir = db._root.join("project-350");
        std::fs::create_dir_all(&proj_dir).unwrap();
        let proj_str = normalize_project_path(&proj_dir.to_string_lossy());

        create_conv(&client, owner, "coord-350", &proj_str);
        create_conv(&client, owner, "worker-live-350", &proj_str);
        let bkey = binding_key(owner, &proj_str);
        let binding_rec = record_put(
            &client,
            owner,
            COORDINATION_BINDING_NAMESPACE,
            &bkey,
            json!({
                "owner": owner,
                "user_id": owner,
                "projectPath": proj_str,
                "conversationId": "coord-350",
                "lifecycleState": "active",
            }),
            None,
            "bind-350",
        )
        .unwrap();
        let binding_rev = binding_rec["version"].as_u64().unwrap();

        let (coord_turn, coord_attempt, coord_task, coord_fence) =
            start_live_attempt(&client, owner, "coord-350", &proj_str, "coord-worker");
        let (_w_turn, _w_attempt, live_worker_task, _w_fence) =
            start_live_attempt(&client, owner, "worker-live-350", &proj_str, "live-worker");

        // 1. Live worker assignment (has an active running job in worker_job.active.list).
        record_put(
            &client,
            owner,
            WORKER_ASSIGNMENT_NAMESPACE,
            &format!("{owner}:aid-live"),
            json!({
                "assignment_id": "aid-live",
                "project_path": proj_str,
                "parent_conversation_id": "coord-350",
                "worker_conversation_id": "worker-live-350",
                "task_id": live_worker_task,
                "status": "running",
            }),
            None,
            "assign-live",
        )
        .unwrap();
        // 2. Terminal assignment (`status: "completed"`).
        record_put(
            &client,
            owner,
            WORKER_ASSIGNMENT_NAMESPACE,
            &format!("{owner}:aid-ended"),
            json!({
                "assignment_id": "aid-ended",
                "project_path": proj_str,
                "parent_conversation_id": "coord-350",
                "worker_conversation_id": "worker-ended-350",
                "task_id": "conversation-attempt:ended",
                "status": "completed",
            }),
            None,
            "assign-ended",
        )
        .unwrap();
        // 3. Zombie assignment that exists when written, then disappears from storage.
        record_put(
            &client,
            owner,
            WORKER_ASSIGNMENT_NAMESPACE,
            &format!("{owner}:aid-zombie"),
            json!({
                "assignment_id": "aid-zombie",
                "project_path": proj_str,
                "parent_conversation_id": "coord-350",
                "worker_conversation_id": "worker-zombie-350",
                "task_id": "conversation-attempt:zombie",
                "status": "running",
            }),
            None,
            "assign-zombie",
        )
        .unwrap();

        let scope = tofu_contracts::coordinator_report::ReportScope {
            owner,
            project_path: proj_str.clone(),
            coordinator_id: "coord-350".to_owned(),
            binding_revision: binding_rev,
        };
        let port = ProductionToolPort::new(proj_dir.clone(), owner, coord_task, None, None)
            .with_storage(Arc::clone(&client), "coord-350".to_owned())
            .with_data_root(db._root.clone())
            .with_session_role(SessionRole::ProjectCoordinatorL1)
            .with_coordinator_report(Binding {
                accepts_files: false,
                accepts_board_updates: true,
                accepts_board_deadlines: false,
                scope: scope.clone(),
                turn_id: coord_turn,
                attempt_id: coord_attempt,
                worker_claim: tofu_contracts::coordinator_report::WorkerClaim {
                    worker_id: "coord-worker".to_owned(),
                    fencing_token: coord_fence,
                },
            });

        // Seed a realistic 350-task board:
        // 250 completed + 40 cancelled + 29 pending + 1 live + 1 ended + 1 zombie + 28 manual in_progress = 350.
        let mut initial_tasks = Vec::with_capacity(350);
        for i in 0..250 {
            initial_tasks.push(json!({
                "title": format!("Completed #{i}"),
                "status": "completed",
                "evidence": format!("verified step {i}"),
            }));
        }
        for i in 0..40 {
            initial_tasks.push(json!({
                "title": format!("Cancelled #{i}"),
                "status": "cancelled",
                "reason": "superseded",
            }));
        }
        for i in 0..29 {
            initial_tasks.push(json!({
                "title": format!("Pending #{i}"),
                "status": "pending",
                "blocker": {"kind": "next_action", "action": format!("Run step {i}")},
            }));
        }
        initial_tasks.push(json!({
            "title": "Live worker task",
            "status": "in_progress",
            "blocker": {"kind": "active_dispatch", "assignmentId": "aid-live"},
        }));
        initial_tasks.push(json!({
            "title": "Ended dispatch task",
            "status": "in_progress",
            "blocker": {"kind": "active_dispatch", "assignmentId": "aid-ended"},
        }));
        initial_tasks.push(json!({
            "title": "Zombie dispatch task",
            "status": "in_progress",
            "blocker": {"kind": "active_dispatch", "assignmentId": "aid-zombie"},
        }));
        for i in 0..28 {
            initial_tasks.push(json!({
                "title": format!("Manual in progress #{i}"),
                "status": "in_progress",
                "progress": "active locally",
            }));
        }
        assert_eq!(initial_tasks.len(), 350);
        let (is_err, res) = call_board(
            &port,
            json!({"summary": "350-task bloated board", "tasks": initial_tasks}),
        );
        assert!(!is_err, "seeding 350-task board must succeed: {res}");
        assert_eq!(res["task_count"], json!(350));

        // Delete `aid-zombie` from storage so it becomes an orphaned missing-assignment row.
        client
            .command(
                "record.delete",
                json!({
                    "namespace": WORKER_ASSIGNMENT_NAMESPACE,
                    "key": format!("{owner}:aid-zombie"),
                    "user_id": owner,
                })
                .as_object(),
                Some("delete-zombie-assignment"),
                None,
            )
            .unwrap();

        // A. Editing an unrelated task OR closing a stale-blocker task must NOT be blocked
        //    by the existing row carrying expired/missing `aid-zombie` or `aid-ended`!
        let (is_err, res) = call_board(
            &port,
            json!({
                "changes": [
                    {"title": "Ended dispatch task", "status": "completed",
                     "evidence": "dispatch ended; archive verified"},
                    {"title": "Pending #0", "progress": "still queued"},
                ],
            }),
        );
        assert!(
            !is_err,
            "closing/editing rows while another row holds a missing assignment blocker must succeed: {res}"
        );

        // B. Newly adding a bogus `active_dispatch` blocker MUST still be rejected with task & id!
        let (is_err, res) = call_board(
            &port,
            json!({
                "changes": [{
                    "title": "Pending #1",
                    "status": "in_progress",
                    "blocker": {"kind": "active_dispatch", "assignmentId": "aid-bogus-nonexistent"},
                }],
            }),
        );
        assert!(is_err, "new bogus active_dispatch blocker must be rejected");
        let err_text = res.to_string();
        assert!(
            err_text.contains("Pending #1") && err_text.contains("aid-bogus-nonexistent"),
            "rejection should name task title and assignment id: {err_text}"
        );

        // C. Slightly misspelled title omitting `status` must fail with closest-title suggestion
        //    instead of silently duplicating a row.
        let (is_err, res) = call_board(
            &port,
            json!({"changes": [{"title": "Live worker tsk", "progress": "typo"}]}),
        );
        assert!(is_err, "misspelled title without status must fail");
        assert!(
            res.to_string().contains("Live worker task"),
            "error must suggest closest board title: {res}"
        );

        // D. Open rows never leave silently: first cancel Pending #28 with a reason,
        //    then in the next update prune all terminal rows and turn the verified
        //    orphan into an accountable cancelled row with a generated reason.
        let (is_err, res) = call_board(
            &port,
            json!({
                "changes": [{
                    "title": "Pending #28",
                    "status": "cancelled",
                    "reason": "obsolete cleanup",
                }],
            }),
        );
        assert!(
            !is_err,
            "cancelling Pending #28 with a reason must succeed: {res}"
        );
        let (is_err, res) = call_board(
            &port,
            json!({
                "prune_terminal": true,
                "prune_orphaned_dispatches": true,
                "summary": "Cleaned 350-task board in one accountable call",
            }),
        );
        assert!(
            !is_err,
            "one-call patch prune on 350-task board must succeed: {res}"
        );
        assert_eq!(res["changed"], json!(true));
        // 250 completed seeded + Ended completed = 251, plus 40 cancelled + Pending #28 cancelled = 292.
        assert_eq!(res["pruned_terminal"], json!(292));
        assert_eq!(res["cancelled_orphaned"], json!(1));
        assert_eq!(res["cancelled_limits"], json!(0));
        assert_eq!(res["pruned_count"], json!(292));
        assert_eq!(res["task_count"], json!(58)); // 28 pending + 1 live + 1 converted cancelled + 28 manual

        // Read back the board and verify exact survivors; the orphan is still on
        // the board as cancelled with a generated reason, not silently removed.
        let (is_err, view) = call_board(&port, json!({"read": {}}));
        assert!(!is_err, "reading cleaned board must succeed: {view}");
        let surviving_titles: HashSet<String> = view["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["title"].as_str().map(str::to_owned))
            .collect();
        assert_eq!(surviving_titles.len(), 58);
        assert!(
            surviving_titles.contains("Live worker task"),
            "genuinely live worker row must NEVER be pruned"
        );
        assert!(
            surviving_titles.contains("Zombie dispatch task"),
            "converted orphan row stays on the board until the next prune"
        );
        let zombie_row = view["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["title"] == "Zombie dispatch task")
            .expect("converted orphan row");
        assert_eq!(zombie_row["status"], json!("cancelled"));
        assert!(
            zombie_row["reason"]
                .as_str()
                .is_some_and(|r| r.contains("orphaned dispatch aid-zombie")),
            "converted orphan row must carry a generated reason: {zombie_row}"
        );
        assert!(!surviving_titles.contains("Ended dispatch task"));
        assert!(!surviving_titles.contains("Pending #28"));
        assert!(!surviving_titles.contains("Completed #0"));
        assert!(!surviving_titles.contains("Cancelled #0"));

        // A later prune archives the converted cancelled row from its terminal state.
        let (is_err, res) = call_board(
            &port,
            json!({"prune_terminal": true, "summary": "Final cleanup"}),
        );
        assert!(
            !is_err,
            "archiving the converted cancelled row must succeed: {res}"
        );
        assert_eq!(res["pruned_terminal"], json!(1));
        assert_eq!(res["pruned_count"], json!(1));
        assert_eq!(res["task_count"], json!(57)); // 28 pending + 1 live + 28 manual
        let (is_err, view) = call_board(&port, json!({"read": {}}));
        assert!(!is_err, "reading final cleaned board must succeed: {view}");
        let surviving_titles: HashSet<String> = view["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["title"].as_str().map(str::to_owned))
            .collect();
        assert_eq!(surviving_titles.len(), 57);
        assert!(surviving_titles.contains("Live worker task"));
        assert!(!surviving_titles.contains("Zombie dispatch task"));
        assert!(!surviving_titles.contains("Ended dispatch task"));
        assert!(!surviving_titles.contains("Pending #28"));
        assert!(!surviving_titles.contains("Completed #0"));
        assert!(!surviving_titles.contains("Cancelled #0"));

        // Verify 100% of durable task history (all 350 tasks) is preserved in storage!
        let history_prefix = task_history::scope_prefix(&json!(scope));
        let mut history_keys = HashSet::new();
        let mut after: Option<String> = None;
        loop {
            let mut q = json!({
                "namespace": contract::history_namespace(),
                "prefix": history_prefix,
                "user_id": owner,
                "limit": 200,
            });
            if let Some(ref cursor) = after {
                q["after_key"] = json!(cursor);
            }
            let page = client
                .query("record.list", q.as_object(), None, None)
                .unwrap();
            let rows = page.as_array().unwrap();
            for row in rows {
                if let Some(t) = row["value"]["title"].as_str() {
                    history_keys.insert(t.to_owned());
                }
            }
            if rows.len() < 200 {
                break;
            }
            after = rows
                .last()
                .and_then(|r| r["key"].as_str())
                .map(str::to_owned);
        }
        assert_eq!(
            history_keys.len(),
            350,
            "100% of all 350 tasks must survive in durable task_history after pruning"
        );
        assert!(history_keys.contains("Completed #0"));
        assert!(history_keys.contains("Cancelled #39"));
        assert!(history_keys.contains("Zombie dispatch task"));
        assert!(history_keys.contains("Pending #28"));
    }

    struct BoardFaultProxy {
        port: u16,
        stop: Arc<std::sync::atomic::AtomicBool>,
        fail_op: Arc<Mutex<Option<(String, Option<String>)>>>,
        recorded: Arc<Mutex<Vec<(String, Value)>>>,
        accept_thread: Option<JoinHandle<()>>,
    }

    impl BoardFaultProxy {
        fn start(backend_port: u16) -> Self {
            use std::io::Write;
            use std::net::{TcpListener, TcpStream};
            use tofu_contracts::storage_protocol::{read_frame, write_frame, Message, Response};

            let listener = TcpListener::bind("127.0.0.1:0").expect("bind proxy");
            let port = listener.local_addr().expect("proxy addr").port();
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let fail_op: Arc<Mutex<Option<(String, Option<String>)>>> = Arc::new(Mutex::new(None));
            let recorded: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));

            let stop_bg = Arc::clone(&stop);
            let fail_bg = Arc::clone(&fail_op);
            let rec_bg = Arc::clone(&recorded);
            let accept_thread = thread::spawn(move || {
                while !stop_bg.load(Ordering::Acquire) {
                    let Ok((mut downstream, _)) = listener.accept() else {
                        break;
                    };
                    if stop_bg.load(Ordering::Acquire) {
                        break;
                    }
                    let fail_conn = Arc::clone(&fail_bg);
                    let rec_conn = Arc::clone(&rec_bg);
                    thread::spawn(move || {
                        let Ok(mut upstream) = TcpStream::connect(("127.0.0.1", backend_port))
                        else {
                            return;
                        };
                        let _ = downstream.set_nodelay(true);
                        let _ = upstream.set_nodelay(true);
                        while let Ok(msg) = read_frame(&mut downstream) {
                            if let Message::Request(ref req) = msg {
                                let payload_val = serde_json::from_slice::<Value>(&req.payload)
                                    .unwrap_or(Value::Null);
                                rec_conn
                                    .lock()
                                    .unwrap_or_else(|p| p.into_inner())
                                    .push((req.operation.clone(), payload_val.clone()));
                                let should_fail = fail_conn
                                    .lock()
                                    .unwrap_or_else(|p| p.into_inner())
                                    .as_ref()
                                    .is_some_and(|(op, key_sub)| {
                                        op == &req.operation
                                            && key_sub.as_ref().is_none_or(|sub| {
                                                payload_val
                                                    .get("key")
                                                    .and_then(Value::as_str)
                                                    .is_some_and(|k| k.contains(sub.as_str()))
                                            })
                                    });
                                if should_fail {
                                    let err_resp = Message::Response(Response {
                                        correlation_id: req.correlation_id,
                                        schema_id: req.schema_id,
                                        payload: Vec::new(),
                                        status: 500,
                                        error_code: Some("injected_fault".into()),
                                        error_message: Some("injected transient error".into()),
                                        retryable: false,
                                    });
                                    if write_frame(&mut downstream, &err_resp).is_err()
                                        || downstream.flush().is_err()
                                    {
                                        break;
                                    }
                                    continue;
                                }
                            }
                            if write_frame(&mut upstream, &msg).is_err()
                                || upstream.flush().is_err()
                            {
                                break;
                            }
                            loop {
                                let Ok(resp) = read_frame(&mut upstream) else {
                                    return;
                                };
                                let done =
                                    !matches!(&resp, Message::ResponseChunk(c) if !c.final_chunk);
                                if write_frame(&mut downstream, &resp).is_err()
                                    || downstream.flush().is_err()
                                {
                                    return;
                                }
                                if done {
                                    break;
                                }
                            }
                        }
                    });
                }
            });

            Self {
                port,
                stop,
                fail_op,
                recorded,
                accept_thread: Some(accept_thread),
            }
        }

        fn client(&self, owner: u64) -> Arc<StorageV2Client> {
            let client = Arc::new(
                StorageV2Client::new(ClientConfig::new(
                    "127.0.0.1",
                    self.port,
                    AUTH_SECRET,
                    owner,
                    Some(TENANT_ID),
                ))
                .expect("proxy client"),
            );
            client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
            client
        }

        fn set_fail(&self, rule: Option<(&str, Option<&str>)>) {
            *self.fail_op.lock().unwrap_or_else(|p| p.into_inner()) =
                rule.map(|(op, key)| (op.to_owned(), key.map(str::to_owned)));
        }

        fn take_recorded(&self) -> Vec<(String, Value)> {
            std::mem::take(&mut *self.recorded.lock().unwrap_or_else(|p| p.into_inner()))
        }
    }

    impl Drop for BoardFaultProxy {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            let _ = std::net::TcpStream::connect(("127.0.0.1", self.port));
            if let Some(handle) = self.accept_thread.take() {
                let _ = handle.join();
            }
        }
    }

    #[test]
    fn collect_orphaned_fails_closed_on_queue_and_assignment_errors_and_reuses_loaded_rows() {
        let owner = 502u64;
        let db = TestDb::start("orphan-fail-closed", owner);
        let proxy = BoardFaultProxy::start(db.port);
        let client = proxy.client(owner);
        let proj_dir = db._root.join("project-fc");
        std::fs::create_dir_all(&proj_dir).unwrap();
        let proj_str = normalize_project_path(&proj_dir.to_string_lossy());

        create_conv(&client, owner, "coord-fc", &proj_str);
        create_conv(&client, owner, "worker-fc-dead", &proj_str);
        create_conv(&client, owner, "worker-fc-dep", &proj_str);
        create_conv(&client, owner, "worker-fc-live-dep", &proj_str);
        let (_lt, _la, live_dep_task, _lf) = start_live_attempt(
            &client,
            owner,
            "worker-fc-live-dep",
            &proj_str,
            "dep-worker",
        );

        for (aid, doc) in [
            (
                "aid-dead",
                json!({
                    "assignment_id": "aid-dead",
                    "project_path": proj_str,
                    "parent_conversation_id": "coord-fc",
                    "worker_conversation_id": "worker-fc-dead",
                    "task_id": "conversation-attempt:dead",
                    "status": "running",
                }),
            ),
            (
                "aid-dep-dead",
                json!({
                    "assignment_id": "aid-dep-dead",
                    "project_path": proj_str,
                    "parent_conversation_id": "coord-fc",
                    "worker_conversation_id": "worker-fc-dep",
                    "task_id": "conversation-attempt:dep-dead",
                    "status": "running",
                }),
            ),
            (
                "aid-dep-live",
                json!({
                    "assignment_id": "aid-dep-live",
                    "project_path": proj_str,
                    "parent_conversation_id": "coord-fc",
                    "worker_conversation_id": "worker-fc-live-dep",
                    "task_id": live_dep_task,
                    "status": "running",
                }),
            ),
            (
                "aid-wait-1",
                json!({
                    "assignment_id": "aid-wait-1",
                    "project_path": proj_str,
                    "parent_conversation_id": "coord-fc",
                    "worker_conversation_id": "worker-fc-wait-1",
                    "task_id": "",
                    "status": "waiting_dependencies",
                    "waiting_on": ["aid-dep-dead"],
                }),
            ),
            (
                "aid-wait-2",
                json!({
                    "assignment_id": "aid-wait-2",
                    "project_path": proj_str,
                    "parent_conversation_id": "coord-fc",
                    "worker_conversation_id": "worker-fc-wait-2",
                    "task_id": "",
                    "status": "waiting_dependencies",
                    "waiting_on": ["aid-dep-dead"],
                }),
            ),
            (
                "aid-wait-live",
                json!({
                    "assignment_id": "aid-wait-live",
                    "project_path": proj_str,
                    "parent_conversation_id": "coord-fc",
                    "worker_conversation_id": "worker-fc-wait-live",
                    "task_id": "",
                    "status": "waiting_dependencies",
                    "waiting_on": ["aid-dep-live"],
                }),
            ),
        ] {
            record_put(
                &client,
                owner,
                WORKER_ASSIGNMENT_NAMESPACE,
                &format!("{owner}:{aid}"),
                doc,
                None,
                &format!("seed-{aid}"),
            )
            .unwrap();
        }

        let scope = tofu_contracts::coordinator_report::ReportScope {
            owner,
            project_path: proj_str.clone(),
            coordinator_id: "coord-fc".to_owned(),
            binding_revision: 1,
        };
        let ctx = StorageToolContext {
            client: &client,
            owner_user_id: owner,
            conversation_id: "coord-fc",
            task_id: "task-fc",
            turn_id: "turn-fc",
            call_id: "call-fc",
            frame_id: 0,
            pending_subframe_folds: None,
        };
        let board = json!({
            "tasks": [
                {"title": "dead", "status": "in_progress", "blocker": {"kind": "active_dispatch", "assignmentId": "aid-dead"}},
                {"title": "dep-dead", "status": "in_progress", "blocker": {"kind": "active_dispatch", "assignmentId": "aid-dep-dead"}},
                {"title": "dep-live", "status": "in_progress", "blocker": {"kind": "active_dispatch", "assignmentId": "aid-dep-live"}},
                {"title": "wait-1", "status": "pending", "blocker": {"kind": "active_dispatch", "assignmentId": "aid-wait-1"}},
                {"title": "wait-2", "status": "pending", "blocker": {"kind": "active_dispatch", "assignmentId": "aid-wait-2"}},
                {"title": "wait-live", "status": "pending", "blocker": {"kind": "active_dispatch", "assignmentId": "aid-wait-live"}},
            ],
        });

        // 1. Transient `queue.list` error must fail closed (nothing marked orphaned).
        proxy.set_fail(Some(("queue.list", None)));
        let orphans = collect_orphaned_active_dispatch_ids(&ctx, &scope, &board);
        assert!(
            orphans.is_empty(),
            "queue.list Err must not mark assignments orphaned: {orphans:?}"
        );

        // 2. Transient `record.get` error on `aid-dead` must keep `aid-dead` non-orphaned.
        proxy.set_fail(Some(("record.get", Some("aid-dead"))));
        let orphans = collect_orphaned_active_dispatch_ids(&ctx, &scope, &board);
        assert!(
            !orphans.contains("aid-dead"),
            "find_assignment Err for aid-dead must fail closed: {orphans:?}"
        );

        // 3. Transient `record.get` error on prerequisite `aid-dep-dead` must keep
        //    both `aid-dep-dead` and its `waiting_dependencies` dependents non-orphaned.
        proxy.set_fail(Some(("record.get", Some("aid-dep-dead"))));
        let orphans = collect_orphaned_active_dispatch_ids(&ctx, &scope, &board);
        assert!(
            !orphans.contains("aid-dep-dead")
                && !orphans.contains("aid-wait-1")
                && !orphans.contains("aid-wait-2"),
            "prerequisite find_assignment Err must fail closed: {orphans:?}"
        );
        assert!(orphans.contains("aid-dead"));

        // 4. Transient `project.dispatch.get` error must not mark a candidate missing/orphaned.
        let missing_board = json!({
            "tasks": [
                {"title": "missing", "status": "in_progress", "blocker": {"kind": "active_dispatch", "assignmentId": "aid-not-in-worker-ns"}},
            ],
        });
        proxy.set_fail(Some(("project.dispatch.get", None)));
        let orphans = collect_orphaned_active_dispatch_ids(&ctx, &scope, &missing_board);
        assert!(
            orphans.is_empty(),
            "project.dispatch.get Err must fail closed: {orphans:?}"
        );

        // 5. Healthy run marks only verified dead rows orphaned, keeps live dep + dependent,
        //    and loads `aid-dep-dead` and `aid-dep-live` only once each (reused from cache).
        proxy.set_fail(None);
        proxy.take_recorded();
        let orphans = collect_orphaned_active_dispatch_ids(&ctx, &scope, &board);
        let expected: HashSet<String> = ["aid-dead", "aid-dep-dead", "aid-wait-1", "aid-wait-2"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        assert_eq!(orphans, expected);
        let calls = proxy.take_recorded();
        for dep in ["aid-dep-dead", "aid-dep-live"] {
            let gets = calls
                .iter()
                .filter(|(op, p)| {
                    op == "record.get"
                        && p.get("key")
                            .and_then(Value::as_str)
                            .is_some_and(|k| k == format!("{owner}:{dep}"))
                })
                .count();
            assert_eq!(
                gets, 1,
                "expected {dep} to be fetched once and reused across dependents, got {gets}"
            );
        }
    }

    struct TerminalFixture {
        db: TestDb,
        client: Arc<StorageV2Client>,
        port: ProductionToolPort,
        scope: tofu_contracts::coordinator_report::ReportScope,
        proj_str: String,
    }

    fn terminal_fixture(label: &str, owner: u64) -> TerminalFixture {
        let db = TestDb::start(label, owner);
        let client = db.client();
        let proj_dir = db._root.join(format!("project-{label}"));
        std::fs::create_dir_all(&proj_dir).unwrap();
        let proj_str = normalize_project_path(&proj_dir.to_string_lossy());
        let router_home = super::super::coordination_runtime::router_home_path(&db._root, owner);
        create_conv(&client, owner, "coord-term", &proj_str);
        create_conv(&client, owner, "router-home", &router_home);
        record_put(
            &client,
            owner,
            COORDINATION_BINDING_NAMESPACE,
            &binding_key(owner, &router_home),
            json!({"owner": owner, "user_id": owner, "projectPath": router_home, "conversationId": "router-home", "lifecycleState": "active"}),
            None,
            "bind-router-home",
        )
        .unwrap();
        let binding_rec = record_put(
            &client,
            owner,
            COORDINATION_BINDING_NAMESPACE,
            &binding_key(owner, &proj_str),
            json!({"owner": owner, "user_id": owner, "projectPath": proj_str, "conversationId": "coord-term", "lifecycleState": "active"}),
            None,
            "bind-project-term",
        )
        .unwrap();
        let binding_rev = binding_rec["version"].as_u64().unwrap();
        let (coord_turn, coord_attempt, coord_task, coord_fence) =
            start_live_attempt(&client, owner, "coord-term", &proj_str, "coord-worker");
        let scope = tofu_contracts::coordinator_report::ReportScope {
            owner,
            project_path: proj_str.clone(),
            coordinator_id: "coord-term".to_owned(),
            binding_revision: binding_rev,
        };
        let port = ProductionToolPort::new(proj_dir, owner, coord_task, None, None)
            .with_storage(Arc::clone(&client), "coord-term".to_owned())
            .with_data_root(db._root.clone())
            .with_session_role(SessionRole::ProjectCoordinatorL1)
            .with_coordinator_report(Binding {
                accepts_files: false,
                accepts_board_updates: true,
                accepts_board_deadlines: false,
                scope: scope.clone(),
                turn_id: coord_turn,
                attempt_id: coord_attempt,
                worker_claim: tofu_contracts::coordinator_report::WorkerClaim {
                    worker_id: "coord-worker".to_owned(),
                    fencing_token: coord_fence,
                },
            });
        TerminalFixture {
            db,
            client,
            port,
            scope,
            proj_str,
        }
    }

    fn attention_records(client: &StorageV2Client, owner: u64) -> Vec<Value> {
        client
            .query(
                "record.list",
                json!({
                    "namespace": tofu_contracts::router_report_notice::OWNER_ATTENTION_NAMESPACE,
                    "user_id": owner,
                    "prefix": format!("{owner}:"),
                })
                .as_object(),
                None,
                None,
            )
            .ok()
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default()
    }

    fn router_home_turns(client: &StorageV2Client, owner: u64) -> Vec<Value> {
        client
            .query(
                "turn.list",
                json!({"conversation_id": "router-home", "user_id": owner}).as_object(),
                None,
                None,
            )
            .ok()
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default()
    }

    fn seed_open_task(f: &TerminalFixture) -> Value {
        let (is_err, res) = call_board(
            &f.port,
            json!({
                "summary": "work running",
                "tasks": [{"title": "Finish fix", "status": "pending", "blocker": {"kind": "next_action", "action": "run tests"}}],
            }),
        );
        assert!(!is_err, "seeding open board must succeed: {res}");
        res
    }

    fn finish_open_task(f: &TerminalFixture) -> Value {
        let (is_err, res) = call_board(
            &f.port,
            json!({"changes": [{"title": "Finish fix", "status": "completed", "progress": "verified", "evidence": "tests passed; fix committed"}]}),
        );
        assert!(!is_err, "completing board task must succeed: {res}");
        res
    }

    #[test]
    fn board_terminal_without_delivery_emits_one_owner_attention_and_router_wake() {
        let owner = 701u64;
        let f = terminal_fixture("terminal-notice", owner);
        seed_open_task(&f);
        finish_open_task(&f);
        let records = attention_records(&f.client, owner);
        assert_eq!(
            records.len(),
            1,
            "expected exactly one attention record: {records:?}"
        );
        let record = &records[0]["value"];
        assert_eq!(record["coordinatorId"], json!("coord-term"));
        assert_eq!(
            record["kind"],
            json!(tofu_contracts::router_report_notice::BOARD_TERMINAL_ATTENTION_KIND)
        );
        assert_eq!(record["projectPath"], json!(f.proj_str));
        assert_eq!(record["terminalTaskCount"], json!(1));
        let turns = router_home_turns(&f.client, owner);
        assert!(
            !turns.is_empty(),
            "Global Router home must receive a wake turn"
        );
        let all = serde_json::to_string(&turns).unwrap();
        assert!(
            all.contains("coord-term"),
            "wake must name the coordinator: {all}"
        );
        assert!(
            all.contains("board terminal notice"),
            "wake must be the typed notice: {all}"
        );
    }

    #[test]
    fn published_delivery_report_suppresses_owner_attention() {
        let owner = 702u64;
        let f = terminal_fixture("terminal-delivered", owner);
        let head_key = tofu_contracts::coordinator_report::head_key(owner, &f.proj_str, digest);
        record_put(
            &f.client,
            owner,
            tofu_contracts::coordinator_report::head_namespace(),
            &head_key,
            json!({
                "scope": f.scope,
                "latest": {
                    "kind": "delivery", "turnId": "coordinator-report:x", "ordinal": 1,
                    "title": "Done", "createdAt": 4_000_000_000_000u64,
                },
                "readOrdinal": -1,
            }),
            None,
            "seed-delivery-report",
        )
        .unwrap();
        seed_open_task(&f);
        finish_open_task(&f);
        assert!(
            attention_records(&f.client, owner).is_empty(),
            "a delivery report covering the transition must suppress owner attention"
        );
        assert!(
            router_home_turns(&f.client, owner).is_empty(),
            "no Router wake when a delivery report covered the transition"
        );
    }

    #[test]
    fn empty_board_transition_emits_no_owner_attention() {
        let owner = 703u64;
        let f = terminal_fixture("terminal-empty", owner);
        let (is_err, res) = call_board(&f.port, json!({"summary": "nothing yet", "tasks": []}));
        assert!(!is_err, "empty board write must succeed: {res}");
        assert!(attention_records(&f.client, owner).is_empty());
        seed_open_task(&f);
        // An open row cannot leave the board silently; cancel it with a reason first.
        let (is_err, res) = call_board(
            &f.port,
            json!({"changes": [{"title": "Finish fix", "status": "cancelled", "reason": "cleared"}]}),
        );
        assert!(
            !is_err,
            "cancelling the open task with a reason must succeed: {res}"
        );
        // Cancelling the last open row makes the board all-terminal (non-empty):
        // that transition records exactly one typed owner-attention row and wakes
        // the Global Router home once.
        let attention_after_cancel = attention_records(&f.client, owner);
        assert_eq!(
            attention_after_cancel.len(),
            1,
            "all-terminal transition must emit one owner-attention row: {attention_after_cancel:?}"
        );
        assert_eq!(
            attention_after_cancel[0]["value"]["kind"],
            json!(tofu_contracts::router_report_notice::BOARD_TERMINAL_ATTENTION_KIND)
        );
        assert_eq!(
            attention_after_cancel[0]["value"]["coordinatorId"],
            json!("coord-term")
        );
        let turns_after_cancel = router_home_turns(&f.client, owner);
        assert_eq!(
            turns_after_cancel.len(),
            2,
            "all-terminal transition must start one Router wake Turn (input + reply): {turns_after_cancel:?}"
        );
        assert!(
            turns_after_cancel.iter().any(|t| t["projection"]["content"]
                .as_str()
                .is_some_and(|c| c.contains("board terminal notice"))),
            "Router wake must carry the typed board-terminal notice: {turns_after_cancel:?}"
        );
        let (is_err, res) = call_board(
            &f.port,
            json!({"summary": "cleared", "tasks": [], "remove_titles": ["Finish fix"]}),
        );
        assert!(!is_err, "clearing board must succeed: {res}");
        assert_eq!(
            attention_records(&f.client, owner).len(),
            attention_after_cancel.len(),
            "empty board transition must not emit additional owner attention"
        );
        assert_eq!(
            router_home_turns(&f.client, owner).len(),
            turns_after_cancel.len(),
            "empty board transition must not wake the Global Router again"
        );
    }

    #[test]
    fn duplicate_title_open_row_renames_via_complete_replacement_and_cannot_drop() {
        let owner = 706u64;
        let f = terminal_fixture("duplicate-title", owner);
        let (is_err, res) = call_board(
            &f.port,
            json!({
                "summary": "duplicate board",
                "tasks": [
                    {"title": "C", "status": "pending",
                     "blocker": {"kind": "next_action", "action": "run check"}},
                    {"title": "C", "status": "cancelled", "reason": "old cancelled"}
                ],
            }),
        );
        assert!(!is_err, "seeding duplicate-title board must succeed: {res}");
        let (is_err, view) = call_board(&f.port, json!({"read": {}}));
        assert!(!is_err, "reading board must succeed: {view}");
        // changes cannot tell same-title rows apart and now names the executable path.
        let (is_err, res) = call_board(
            &f.port,
            json!({"changes": [{"title": "C", "status": "cancelled", "reason": "stop"}]}),
        );
        assert!(is_err, "ambiguous changes must fail closed");
        let err = res.to_string();
        assert!(
            err.contains("ambiguous")
                && err.contains("complete replacement")
                && err.contains("remove_titles"),
            "error must name the executable recovery path: {err}"
        );
        // Dropping the open row without a successor stays refused.
        let (is_err, res) = call_board(
            &f.port,
            json!({
                "summary": "duplicate board",
                "tasks": [{"title": "C", "status": "cancelled", "reason": "old cancelled", "progress": "edited"}],
                "remove_titles": ["C"],
            }),
        );
        assert!(is_err, "omitting the open row must fail closed: {res}");
        // Complete replacement renames the open row to a distinct title (listing the
        // omitted old title in remove_titles); the open obligation survives.
        let (is_err, res) = call_board(
            &f.port,
            json!({
                "summary": "duplicate board",
                "tasks": [
                    {"title": "C renamed", "status": "pending",
                     "blocker": {"kind": "next_action", "action": "run check"}},
                    {"title": "C", "status": "cancelled", "reason": "old cancelled"}
                ],
                "remove_titles": ["C"],
            }),
        );
        assert!(!is_err, "complete replacement rename must succeed: {res}");
        let (is_err, view) = call_board(&f.port, json!({"read": {}}));
        assert!(!is_err, "reading renamed board must succeed: {view}");
        let titles: Vec<&str> = view["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["title"].as_str())
            .collect();
        assert_eq!(titles, vec!["C renamed", "C"]);
        // Now the renamed open row can be closed by exact title.
        let (is_err, res) = call_board(
            &f.port,
            json!({"changes": [{"title": "C renamed", "status": "cancelled", "reason": "superseded"}]}),
        );
        assert!(!is_err, "closing renamed open row must succeed: {res}");
    }

    #[test]
    fn prune_limits_flag_alone_converts_in_place_and_next_prune_archives() {
        let owner = 705u64;
        let f = terminal_fixture("prune-limits", owner);
        let (is_err, res) = call_board(
            &f.port,
            json!({
                "summary": "limit board",
                "tasks": [{
                    "title": "GPU boundary",
                    "status": "pending",
                    "blocker": {
                        "kind": "needs_external_resource",
                        "resource": "GPU quota",
                        "check": "nvidia-smi",
                        "unavailable": true,
                        "limit": "no quota this cycle",
                    },
                }],
            }),
        );
        assert!(!is_err, "seeding limit row must succeed: {res}");
        // prune_limits alone is a valid patch mode and converts the open limit row
        // in place to cancelled+reason; it stays on the board for the next prune.
        let (is_err, res) = call_board(&f.port, json!({"prune_limits": true}));
        assert!(
            !is_err,
            "prune_limits=true alone must execute as a patch: {res}"
        );
        assert_eq!(res["changed"], json!(true));
        assert_eq!(res["cancelled_limits"], json!(1));
        assert_eq!(res["pruned_count"], json!(0));
        assert_eq!(res["task_count"], json!(1));
        let (is_err, view) = call_board(&f.port, json!({"read": {}}));
        assert!(!is_err, "reading board must succeed: {view}");
        let row = &view["tasks"][0];
        assert_eq!(row["title"], json!("GPU boundary"));
        assert_eq!(row["status"], json!("cancelled"));
        assert!(row["reason"]
            .as_str()
            .is_some_and(|r| r.contains("auto-cancelled by prune_limits")));
        assert!(row.get("blocker").is_none());
        // A later prune_terminal archives the converted terminal row.
        let (is_err, res) = call_board(&f.port, json!({"prune_terminal": true}));
        assert!(!is_err, "prune_terminal must archive converted rows: {res}");
        assert_eq!(res["pruned_terminal"], json!(1));
        assert_eq!(res["pruned_count"], json!(1));
        assert_eq!(res["task_count"], json!(0));
        // Existing patch flags remain accepted by the argument gate.
        for args in [
            json!({"prune_terminal": true}),
            json!({"prune_orphaned_dispatches": true}),
        ] {
            let (is_err, res) = call_board(&f.port, args.clone());
            assert!(
                !is_err,
                "existing prune flag must stay accepted {args}: {res}"
            );
        }
    }

    #[test]
    fn repeated_terminal_settlement_is_idempotent() {
        let owner = 704u64;
        let f = terminal_fixture("terminal-idempotent", owner);
        seed_open_task(&f);
        finish_open_task(&f);
        let records = attention_records(&f.client, owner);
        let turns = router_home_turns(&f.client, owner);
        assert_eq!(records.len(), 1);
        assert!(!turns.is_empty());
        let receipt = records[0]["value"].clone();
        assert_eq!(
            receipt["kind"],
            json!(tofu_contracts::router_report_notice::BOARD_TERMINAL_ATTENTION_KIND)
        );
        assert_eq!(receipt["status"], json!("open"));
        let head = f
            .client
            .query(
                "record.get",
                json!({
                    "namespace": contract::namespace(),
                    "key": contract::head_key(&f.scope, digest),
                    "user_id": owner,
                })
                .as_object(),
                None,
                None,
            )
            .unwrap();
        let board = head["value"]["board"].clone();
        // Repeated settlements return the same client-visible terminal receipt
        // without writing a second record or replaying the Router wake.
        for _ in 0..2 {
            let again = super::super::coordination_runtime::emit_board_terminal_owner_attention(
                &f.client,
                &f.scope,
                &board,
                0,
                Some(&f.db._root),
            );
            assert_eq!(
                again.as_ref(),
                Some(&receipt),
                "repeated settlement must idempotently return the stored terminal receipt"
            );
        }
        assert_eq!(
            attention_records(&f.client, owner),
            records,
            "repeated settlement must not change the client-visible attention state"
        );
        assert_eq!(
            router_home_turns(&f.client, owner),
            turns,
            "repeated settlement must not replay the Router wake"
        );
        // Repeated client polling returns the same terminal board and changes
        // neither the attention record nor the Router wake state.
        let (is_err, view1) = call_board(&f.port, json!({"read": {}}));
        assert!(!is_err, "reading terminal board must succeed: {view1}");
        let (is_err, view2) = call_board(&f.port, json!({"read": {}}));
        assert!(!is_err, "repeated read must succeed: {view2}");
        assert_eq!(view1, view2);
        assert_eq!(attention_records(&f.client, owner), records);
        assert_eq!(router_home_turns(&f.client, owner), turns);
        // A later client board poll that edits an already-terminal board stays
        // terminal and does not replay the completed settlement.
        let (is_err, res) = call_board(
            &f.port,
            json!({"changes": [{"title": "Finish fix", "progress": "verified twice"}]}),
        );
        assert!(!is_err, "all-terminal board edit must succeed: {res}");
        assert_eq!(attention_records(&f.client, owner), records);
        assert_eq!(router_home_turns(&f.client, owner), turns);
    }
}
