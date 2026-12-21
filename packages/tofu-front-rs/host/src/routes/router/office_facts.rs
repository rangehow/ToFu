use crate::routes::{is_strict_int, normalize_project_path, NativeRoutes, RouteStorageError};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};

use super::bindings::*;
use super::office_facts_support::*;
use super::proactive_questions::*;
use super::watchdog_review::*;
use super::RECORD_LIST_PROTOCOL_MAX_PAGE;

fn is_running_job_status(job: &Value) -> bool {
    let Some(status) = job
        .get("status")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return true;
    };
    matches!(
        status.to_ascii_lowercase().as_str(),
        "running" | "in_progress" | "active" | "claimed" | "waiting_human" | "awaiting_human"
    )
}

fn is_running_bg_command(bg: &Value) -> bool {
    let Some(status) = bg
        .get("status")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return true;
    };
    matches!(
        status.to_ascii_lowercase().as_str(),
        "running" | "in_progress" | "active" | "starting"
    )
}

fn is_running_swarm(sw: &Value) -> bool {
    if let Some(agents) = sw.get("agents").and_then(Value::as_array) {
        return agents.iter().any(|agent| {
            agent
                .get("status")
                .and_then(Value::as_str)
                .is_some_and(|s| {
                    matches!(
                        s.to_ascii_lowercase().as_str(),
                        "running" | "in_progress" | "active"
                    )
                })
        });
    }
    let Some(status) = sw
        .get("status")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return true;
    };
    matches!(
        status.to_ascii_lowercase().as_str(),
        "running" | "in_progress" | "active"
    )
}

pub(super) async fn read_office_facts(
    routes: &NativeRoutes,
    owner_id: i64,
) -> Result<OfficeProjection, RouteStorageError> {
    let watchdog = watchdog_location(routes, owner_id);
    let mut busy = OfficeFactGroup {
        facts: BTreeMap::new(),
        coverage: "complete",
    };
    let mut reports = OfficeFactGroup {
        facts: BTreeMap::new(),
        coverage: "complete",
    };
    let mut decisions = OfficeFactGroup {
        facts: BTreeMap::new(),
        coverage: "complete",
    };
    let mut documents = OfficeFactGroup {
        facts: BTreeMap::new(),
        coverage: "complete",
    };
    let mut boards = OfficeFactGroup {
        facts: BTreeMap::new(),
        coverage: "complete",
    };
    let mut alarms = OfficeFactGroup {
        facts: BTreeMap::new(),
        coverage: "complete",
    };
    let mut board_bindings = BTreeMap::new();
    let mut coordinator_convs = std::collections::BTreeSet::new();
    let mut tracked_convs = std::collections::BTreeSet::new();
    let mut leads_by_conv: HashMap<String, Value> = HashMap::new();
    let mut placements_by_conv: HashMap<String, Value> = HashMap::new();
    let mut watchdog_conv_id = String::new();
    let mut placements: Map<String, Value> = Map::new();

    // Run the 5 independent owner-wide reads concurrently with the per-project
    // binding resolution + progress/report/assignment fan-out.
    let mut busy_q = Map::new();
    busy_q.insert("user_id".to_owned(), Value::from(owner_id));
    busy_q.insert(
        "task_kinds".to_owned(),
        json!([
            "conversation-attempt",
            tofu_contracts::conversation_dispatch::PLANNER_JOB_KIND
        ]),
    );
    let q_prefix = format!("{owner_id}:");
    let owner_prefix = format!("{owner_id}:");

    let projects_fut = async {
        let mut all_rows: Vec<Value> = Vec::new();
        let mut after_key = String::new();
        loop {
            let rows = coordination_binding_page_with_limit(
                routes,
                owner_id,
                &after_key,
                RECORD_LIST_PROTOCOL_MAX_PAGE,
            )
            .await?;
            let count = rows.len();
            let last_key = rows
                .last()
                .and_then(|row| row["key"].as_str())
                .unwrap_or("")
                .to_owned();
            all_rows.extend(rows);
            if count < RECORD_LIST_PROTOCOL_MAX_PAGE || last_key.is_empty() || last_key == after_key
            {
                break;
            }
            after_key = last_key;
        }
        let mut wd_conv = String::new();
        let mut project_rows: Vec<(String, &Value)> = Vec::new();
        for row in &all_rows {
            let project = row["value"]["projectPath"]
                .as_str()
                .expect("validated binding path");
            let project = normalize_project_path(project);
            if project == watchdog {
                if let Some(conv_id) = row["value"]["conversationId"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                {
                    wd_conv = conv_id.to_owned();
                }
                continue;
            }
            project_rows.push((project, row));
        }
        let resolved_bindings =
            resolve_coordination_binding_rows_batch(routes, owner_id, project_rows).await;
        let mut available_bindings = Vec::new();
        let mut unavailable_convs = Vec::new();
        let mut had_binding_err = false;
        for res in resolved_bindings {
            match res {
                Ok(binding) if binding.availability == "available" => {
                    available_bindings.push(binding);
                }
                Ok(binding) => {
                    if !binding.conversation_id.is_empty() {
                        unavailable_convs.push(binding.conversation_id);
                    }
                }
                Err(_) => {
                    had_binding_err = true;
                }
            }
        }
        let project_paths: Vec<String> = available_bindings
            .iter()
            .map(|binding| binding.project_path.clone())
            .collect();
        let (batched_heads, batched_reports, batched_assignments) = tokio::join!(
            crate::routes::projects::read_progress_heads_batch(
                routes,
                owner_id,
                &available_bindings,
            ),
            crate::routes::projects::coordinator_report_metadata_batch(
                routes,
                owner_id,
                &available_bindings,
            ),
            read_project_dispatch_assignments_for_office_batch(routes, owner_id, &project_paths),
        );
        let project_results: Vec<_> = available_bindings
            .into_iter()
            .zip(batched_heads)
            .zip(batched_reports)
            .zip(batched_assignments)
            .map(|(((binding, head_res), report_res), assignments_res)| {
                (binding, head_res, report_res, assignments_res)
            })
            .collect();
        Ok::<_, RouteStorageError>((wd_conv, unavailable_convs, had_binding_err, project_results))
    };

    let bg_activity_fut = async {
        let execution = routes.task_execution().cloned()?;
        crate::spawn_blocking(move || execution.background_activity(owner_id))
            .await
            .ok()
            .and_then(Result::ok)
    };

    let (
        projects_res,
        worker_rows_res,
        busy_jobs_res,
        questions_res,
        live_sigs,
        contract_sigs,
        bg_activity,
    ) = tokio::join!(
        projects_fut,
        list_namespace_records(routes, owner_id, WORKER_ASSIGNMENT_NAMESPACE, ""),
        routes.query("worker_job.active.list", busy_q),
        list_namespace_records(routes, owner_id, QUESTIONS_NAMESPACE, &q_prefix),
        list_namespace_records(routes, owner_id, WATCHDOG_SIGNALS_NAMESPACE, "sig:"),
        list_namespace_records(
            routes,
            owner_id,
            WATCHDOG_OPEN_SIGNALS_NAMESPACE,
            &owner_prefix,
        ),
        bg_activity_fut,
    );
    let (wd_conv, unavailable_convs, had_binding_err, project_results) = projects_res?;
    if !wd_conv.is_empty() {
        watchdog_conv_id = wd_conv.clone();
        tracked_convs.insert(wd_conv.clone());
        coordinator_convs.insert(wd_conv);
    }
    for conv_id in unavailable_convs {
        tracked_convs.insert(conv_id.clone());
        coordinator_convs.insert(conv_id);
    }
    if had_binding_err {
        reports.coverage = "unavailable";
        boards.coverage = "unavailable";
        documents.coverage = "unavailable";
    }
    for (binding, head_res, report_res, assignments_res) in project_results {
        coordinator_convs.insert(binding.conversation_id.clone());
        tracked_convs.insert(binding.conversation_id.clone());
        let lead = json!({
            "conversationId": binding.conversation_id,
            "projectPath": binding.project_path,
        });
        leads_by_conv.insert(binding.conversation_id.clone(), lead.clone());
        match head_res {
            Ok(Some(head)) => {
                let revision = head
                    .get("board")
                    .and_then(|board| board["revision"].as_u64());
                if let Some(revision) = revision.filter(|revision| *revision > 0) {
                    let fact = tofu_channels_router::router::office_facts::board_fact(
                        &lead,
                        &json!(revision),
                    );
                    if let Some(key) = boards.insert_fact(fact) {
                        board_bindings.insert(key, binding.revision);
                    }
                } else {
                    boards.coverage = "unavailable";
                }
            }
            Ok(None) => {}
            Err(_) => boards.coverage = "unavailable",
        }
        match report_res {
            Ok(report) if !report["latest"].is_null() => {
                let mut pointer = report["latest"].clone();
                pointer["unread"] = report["unread"].clone();
                reports.insert_fact(tofu_channels_router::router::office_facts::report_fact(
                    &lead, &pointer,
                ));
            }
            Ok(_) => {}
            Err(_) => reports.coverage = "unavailable",
        }
        match assignments_res {
            Ok(assignments) => {
                for asgn in assignments {
                    let aid = asgn.get("id").and_then(Value::as_str).unwrap_or("");
                    if aid.is_empty() {
                        continue;
                    }
                    let req = &asgn["request"];
                    let grant = &asgn["grant"];
                    if grant.get("owner").and_then(is_strict_int) != Some(owner_id)
                        || req.get("coordinatorId").and_then(Value::as_str)
                            != Some(binding.conversation_id.as_str())
                    {
                        continue;
                    }
                    let recipient = req.get("recipientId").and_then(Value::as_str).unwrap_or("");
                    if !recipient.is_empty() {
                        tracked_convs.insert(recipient.to_owned());
                        placements_by_conv
                            .entry(recipient.to_owned())
                            .or_insert_with(|| {
                                json!({
                                    "projectPath": binding.project_path,
                                    "coordinatorId": binding.conversation_id,
                                    "assignmentId": aid,
                                })
                            });
                    }
                    if let Some(attempt_id) = asgn
                        .pointer("/execution/attemptId")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        placements.insert(
                            format!("conversation-attempt:{attempt_id}"),
                            json!({
                                "projectPath": binding.project_path,
                                "coordinatorId": binding.conversation_id,
                                "assignmentId": aid,
                            }),
                        );
                    }
                    let turn_id = asgn.pointer("/execution/turnId").and_then(Value::as_str);
                    let review = asgn.get("review").and_then(Value::as_object);
                    if let Some(rev_obj) = review {
                        if rev_obj.get("decision").and_then(Value::as_str) == Some("accept")
                            && !recipient.is_empty()
                        {
                            let rev = rev_obj
                                .get("resultRevision")
                                .and_then(is_strict_int)
                                .or_else(|| grant.get("revision").and_then(is_strict_int))
                                .unwrap_or(1);
                            let mut doc_in = Map::new();
                            doc_in.insert("assignmentId".to_owned(), json!(aid));
                            doc_in.insert("conversationId".to_owned(), json!(recipient));
                            doc_in.insert("projectPath".to_owned(), json!(binding.project_path));
                            doc_in
                                .insert("coordinatorId".to_owned(), json!(binding.conversation_id));
                            doc_in.insert("revision".to_owned(), json!(rev));
                            if let Some(tid) = turn_id.filter(|s| !s.is_empty()) {
                                doc_in.insert("turnId".to_owned(), json!(tid));
                            }
                            documents.insert_fact(
                                tofu_channels_router::router::office_facts::document_fact(
                                    &Value::Object(doc_in),
                                ),
                            );
                        }
                    } else if !asgn["execution"].is_null()
                        && !recipient.is_empty()
                        && grant.get("revoked") != Some(&Value::Bool(true))
                    {
                        let status = asgn
                            .pointer("/execution/status")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        if status == "completed" {
                            let rev = asgn
                                .pointer("/execution/resultRevision")
                                .and_then(is_strict_int)
                                .or_else(|| grant.get("revision").and_then(is_strict_int))
                                .unwrap_or(1);
                            let mut res_in = Map::new();
                            res_in.insert("assignmentId".to_owned(), json!(aid));
                            res_in.insert("conversationId".to_owned(), json!(recipient));
                            res_in.insert("projectPath".to_owned(), json!(binding.project_path));
                            res_in
                                .insert("coordinatorId".to_owned(), json!(binding.conversation_id));
                            res_in.insert("revision".to_owned(), json!(rev));
                            if let Some(tid) = turn_id.filter(|s| !s.is_empty()) {
                                res_in.insert("turnId".to_owned(), json!(tid));
                            }
                            reports.insert_fact(
                                tofu_channels_router::router::office_facts::result_fact(
                                    &Value::Object(res_in),
                                ),
                            );
                        } else if matches!(status, "failed" | "orphaned" | "stalled")
                            && !matches!(
                                asgn.get("review_status")
                                    .or_else(|| asgn.get("reviewStatus"))
                                    .and_then(Value::as_str),
                                Some(
                                    "accepted" | "landed" | "dismissed" | "archived" | "superseded"
                                )
                            )
                            && !json_truthy(asgn.get("archivedByOwnerAt"))
                        {
                            let rev = asgn
                                .pointer("/execution/resultRevision")
                                .and_then(is_strict_int)
                                .or_else(|| grant.get("revision").and_then(is_strict_int))
                                .unwrap_or(1);
                            let mut res_in = Map::new();
                            res_in.insert("assignmentId".to_owned(), json!(aid));
                            res_in.insert("conversationId".to_owned(), json!(recipient));
                            res_in.insert("projectPath".to_owned(), json!(binding.project_path));
                            res_in
                                .insert("coordinatorId".to_owned(), json!(binding.conversation_id));
                            res_in.insert("revision".to_owned(), json!(rev));
                            res_in.insert("reportKind".to_owned(), json!("blocked"));
                            res_in.insert("unread".to_owned(), Value::Bool(true));
                            if let Some(tid) = turn_id.filter(|s| !s.is_empty()) {
                                res_in.insert("turnId".to_owned(), json!(tid));
                            }
                            reports.insert_fact(
                                tofu_channels_router::router::office_facts::result_fact(
                                    &Value::Object(res_in),
                                ),
                            );
                        }
                    }
                }
            }
            Err(_) => documents.coverage = "unavailable",
        }
    }

    // Also include published/completed and unreviewed-failed worker assignments from `project.worker.assignment.v1`.
    if let Ok(worker_rows) = worker_rows_res {
        for row in worker_rows {
            let Some(val) = row.get("value").and_then(Value::as_object) else {
                continue;
            };
            if val
                .get("owner")
                .or_else(|| val.get("user_id"))
                .or_else(|| val.get("userId"))
                .and_then(is_strict_int)
                .is_some_and(|o| o != owner_id)
            {
                continue;
            }
            let aid = val
                .get("assignment_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let worker_conv = val
                .get("worker_conversation_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let parent_conv = val
                .get("parent_conversation_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let proj_path = val
                .get("project_path")
                .and_then(Value::as_str)
                .unwrap_or("");
            if aid.is_empty() || worker_conv.is_empty() || proj_path.is_empty() {
                continue;
            }
            tracked_convs.insert(worker_conv.to_owned());
            let mut conv_pl = Map::new();
            conv_pl.insert(
                "projectPath".to_owned(),
                json!(normalize_project_path(proj_path)),
            );
            conv_pl.insert("assignmentId".to_owned(), json!(aid));
            if !parent_conv.is_empty() {
                tracked_convs.insert(parent_conv.to_owned());
                conv_pl.insert("coordinatorId".to_owned(), json!(parent_conv));
            }
            placements_by_conv
                .entry(worker_conv.to_owned())
                .or_insert_with(|| Value::Object(conv_pl.clone()));
            if let Some(task_id) = val
                .get("task_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                placements
                    .entry(task_id.to_owned())
                    .or_insert(Value::Object(conv_pl));
            }
            let status = val.get("status").and_then(Value::as_str).unwrap_or("");
            let review_decision = val
                .get("review_decision")
                .or_else(|| val.get("decision"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if matches!(status, "published" | "accepted")
                || review_decision == "accept"
                || val.get("accepted").and_then(Value::as_bool) == Some(true)
                || (status == "completed" && val.get("published_at").is_some_and(|v| !v.is_null()))
            {
                let mut doc_in = Map::new();
                doc_in.insert("assignmentId".to_owned(), json!(aid));
                doc_in.insert("conversationId".to_owned(), json!(worker_conv));
                doc_in.insert(
                    "projectPath".to_owned(),
                    json!(normalize_project_path(proj_path)),
                );
                if !parent_conv.is_empty() {
                    doc_in.insert("coordinatorId".to_owned(), json!(parent_conv));
                }
                doc_in.insert("revision".to_owned(), json!(1));
                if let Some(tid) = val
                    .get("turn_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    doc_in.insert("turnId".to_owned(), json!(tid));
                }
                documents.insert_fact(tofu_channels_router::router::office_facts::document_fact(
                    &Value::Object(doc_in),
                ));
            } else if matches!(status, "failed" | "orphaned" | "stalled")
                && !matches!(
                    val.get("review_status")
                        .or_else(|| val.get("reviewStatus"))
                        .and_then(Value::as_str),
                    Some("accepted" | "landed" | "dismissed" | "archived" | "superseded")
                )
                && !json_truthy(val.get("archivedByOwnerAt"))
            {
                let mut res_in = Map::new();
                res_in.insert("assignmentId".to_owned(), json!(aid));
                res_in.insert("conversationId".to_owned(), json!(worker_conv));
                res_in.insert(
                    "projectPath".to_owned(),
                    json!(normalize_project_path(proj_path)),
                );
                if !parent_conv.is_empty() {
                    res_in.insert("coordinatorId".to_owned(), json!(parent_conv));
                }
                res_in.insert("revision".to_owned(), json!(1));
                res_in.insert("reportKind".to_owned(), json!("blocked"));
                res_in.insert("unread".to_owned(), Value::Bool(true));
                if let Some(tid) = val
                    .get("turn_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    res_in.insert("turnId".to_owned(), json!(tid));
                }
                reports.insert_fact(tofu_channels_router::router::office_facts::result_fact(
                    &Value::Object(res_in),
                ));
            }
        }
    }

    // 1. Live busy jobs via `worker_job.active.list`.
    // Only genuinely executing jobs count as `busy`; `queued` / `suspended`
    // jobs wait on their assignment state rather than appearing falsely busy.
    match busy_jobs_res {
        Ok(Value::Array(jobs)) => {
            let mut running = Map::new();
            let attach_placement = |placements: &mut Map<String, Value>,
                                    leads_by_conv: &HashMap<String, Value>,
                                    placements_by_conv: &HashMap<String, Value>,
                                    conv_id: &str,
                                    task_id: &str| {
                if placements.contains_key(task_id) {
                    return;
                }
                if let Some(lead) = leads_by_conv.get(conv_id) {
                    if let Some(proj) = lead.get("projectPath").and_then(Value::as_str) {
                        placements.insert(task_id.to_owned(), json!({ "projectPath": proj }));
                        return;
                    }
                }
                if let Some(pl) = placements_by_conv.get(conv_id) {
                    placements.insert(task_id.to_owned(), pl.clone());
                }
            };
            for job in jobs {
                let job_owner = job
                    .get("userId")
                    .or_else(|| job.get("user_id"))
                    .and_then(is_strict_int);
                if job_owner.is_some_and(|u| u != owner_id) {
                    continue;
                }
                if !is_running_job_status(&job) {
                    continue;
                }
                let conv_id = job
                    .get("conversationId")
                    .or_else(|| job.get("conversation_id"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let task_id = job
                    .get("taskId")
                    .or_else(|| job.get("task_id"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if conv_id.is_empty() || task_id.is_empty() {
                    continue;
                }
                tracked_convs.insert(conv_id.to_owned());
                attach_placement(
                    &mut placements,
                    &leads_by_conv,
                    &placements_by_conv,
                    conv_id,
                    task_id,
                );
                running.insert(conv_id.to_owned(), Value::String(task_id.to_owned()));
            }
            // Also include live in-process background commands & actively running
            // swarms so Office `busy` reflects real background/swarm work
            // (already fetched concurrently in the top-level join).
            if let Some(activity) = bg_activity {
                if let Some(arr) = activity.get("backgroundCommands").and_then(Value::as_array) {
                    for bg in arr {
                        if !is_running_bg_command(bg) {
                            continue;
                        }
                        let cid = bg
                            .get("conversation_id")
                            .or_else(|| bg.get("conversationId"))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let cmd_id = bg
                            .get("command_id")
                            .or_else(|| bg.get("commandId"))
                            .and_then(Value::as_str)
                            .unwrap_or("bg");
                        if !cid.is_empty() && !running.contains_key(cid) {
                            tracked_convs.insert(cid.to_owned());
                            let key = format!("bg:{cmd_id}");
                            attach_placement(
                                &mut placements,
                                &leads_by_conv,
                                &placements_by_conv,
                                cid,
                                &key,
                            );
                            running.insert(cid.to_owned(), Value::String(key));
                        }
                    }
                }
                if let Some(arr) = activity.get("swarms").and_then(Value::as_array) {
                    for sw in arr {
                        if !is_running_swarm(sw) {
                            continue;
                        }
                        let cid = sw
                            .get("conversation_id")
                            .or_else(|| sw.get("conversationId"))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let tid = sw
                            .get("task_id")
                            .or_else(|| sw.get("taskId"))
                            .and_then(Value::as_str)
                            .unwrap_or("swarm");
                        if !cid.is_empty() && !running.contains_key(cid) {
                            tracked_convs.insert(cid.to_owned());
                            let key = format!("swarm:{tid}");
                            attach_placement(
                                &mut placements,
                                &leads_by_conv,
                                &placements_by_conv,
                                cid,
                                &key,
                            );
                            running.insert(cid.to_owned(), Value::String(key));
                        }
                    }
                }
            }
            let res = tofu_channels_router::router::office_facts::build_busy_facts(&json!({
                "running": Value::Object(running),
                "placements": Value::Object(placements),
                "previous": [],
            }));
            if let Some(map) = res.get("facts").and_then(Value::as_object) {
                for (k, v) in map {
                    busy.facts.insert(k.clone(), v.clone());
                }
            }
        }
        Ok(Value::Null) => {}
        Ok(_) | Err(_) => busy.coverage = "unavailable",
    }

    // 2. Open owner decisions/questions via `router.proactive.questions.v1`.
    match questions_res {
        Ok(rows) => {
            for row in rows {
                let Some(val) = row.get("value").and_then(Value::as_object) else {
                    continue;
                };
                if val
                    .get("owner")
                    .and_then(is_strict_int)
                    .is_some_and(|o| o != owner_id)
                {
                    continue;
                }
                if json_truthy(val.get("answeredAt"))
                    || json_truthy(val.get("withdrawnAt"))
                    || json_truthy(val.get("defaultAcceptedAt"))
                    || val
                        .get("status")
                        .and_then(Value::as_str)
                        .is_some_and(|s| !matches!(s, "open" | "pending"))
                {
                    continue;
                }
                let cid = val
                    .get("coordinatorId")
                    .or_else(|| val.get("conversationId"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let gid = val
                    .get("guidanceId")
                    .or_else(|| val.get("questionId"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if cid.is_empty() || gid.is_empty() {
                    continue;
                }
                tracked_convs.insert(cid.to_owned());
                let proj = val
                    .get("projectPath")
                    .and_then(Value::as_str)
                    .map(normalize_project_path)
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        leads_by_conv
                            .get(cid)
                            .and_then(|l| l.get("projectPath"))
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    });
                let mut lead = Map::new();
                lead.insert("conversationId".to_owned(), json!(cid));
                if let Some(p) = proj {
                    lead.insert("projectPath".to_owned(), json!(p));
                }
                let mut q_fact_in = Map::new();
                q_fact_in.insert("guidanceId".to_owned(), json!(gid));
                q_fact_in.insert(
                    "blocking".to_owned(),
                    Value::Bool(json_truthy(val.get("blocking"))),
                );
                if let Some(tid) = val
                    .get("turnId")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    q_fact_in.insert("turnId".to_owned(), json!(tid));
                }
                decisions.insert_fact(tofu_channels_router::router::office_facts::question_fact(
                    &Value::Object(lead),
                    &Value::Object(q_fact_in),
                ));
            }
        }
        Err(_) => decisions.coverage = "unavailable",
    }

    // 3. Open Watchdog signals via `watchdog.signals.v1` and `router.watchdog.open.v1`.
    let mut alarm_inputs: Vec<Value> = Vec::new();
    let mut seen_signal_ids = std::collections::HashSet::new();
    match live_sigs {
        Ok(rows) => {
            for row in rows {
                let Some(val) = row.get("value").and_then(Value::as_object) else {
                    continue;
                };
                if val.get("status").and_then(Value::as_str) != Some("open") {
                    continue;
                }
                let sid = val
                    .get("id")
                    .or_else(|| val.get("signalId"))
                    .and_then(Value::as_str)
                    .or_else(|| row.get("key").and_then(Value::as_str))
                    .unwrap_or("");
                if sid.is_empty() || !seen_signal_ids.insert(sid.to_owned()) {
                    continue;
                }
                let cid = val
                    .get("conversation_id")
                    .or_else(|| val.get("conversationId"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if super::is_ephemeral_probe_conv_id(cid) {
                    continue;
                }
                if !cid.is_empty() {
                    tracked_convs.insert(cid.to_owned());
                }
                alarm_inputs.push(json!({
                    "signalId": sid,
                    "conversationId": cid,
                }));
            }
        }
        Err(_) => alarms.coverage = "unavailable",
    }
    match contract_sigs {
        Ok(rows) => {
            for row in rows {
                let Some(val) = row.get("value").and_then(Value::as_object) else {
                    continue;
                };
                if val
                    .get("owner")
                    .and_then(is_strict_int)
                    .is_some_and(|u| u != owner_id)
                {
                    continue;
                }
                if json_truthy(val.get("resolvedAt"))
                    || matches!(
                        val.get("status").and_then(Value::as_str),
                        Some("resolved" | "closed")
                    )
                {
                    continue;
                }
                let sid = val
                    .get("signalId")
                    .or_else(|| val.get("id"))
                    .and_then(Value::as_str)
                    .or_else(|| row.get("key").and_then(Value::as_str))
                    .unwrap_or("");
                if sid.is_empty() || !seen_signal_ids.insert(sid.to_owned()) {
                    continue;
                }
                let cid = val
                    .get("conversationId")
                    .or_else(|| val.get("conversation_id"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if super::is_ephemeral_probe_conv_id(cid) {
                    continue;
                }
                if !cid.is_empty() {
                    tracked_convs.insert(cid.to_owned());
                }
                alarm_inputs.push(json!({
                    "signalId": sid,
                    "conversationId": cid,
                }));
            }
        }
        Err(_) => alarms.coverage = "unavailable",
    }
    if alarms.coverage == "complete" {
        let map = tofu_channels_router::router::office_facts::build_alarm_facts(
            &alarm_inputs,
            &watchdog_conv_id,
        );
        for (k, v) in map {
            alarms.facts.insert(k, v);
        }
    }

    Ok(OfficeProjection {
        busy,
        reports,
        decisions,
        documents,
        boards,
        alarms,
        board_bindings,
        coordinator_convs,
        tracked_convs,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::{sha256_hex, ApiStoragePort};
    use std::sync::Arc;

    struct OfficeFactsFailedAndWaitingStore;

    impl ApiStoragePort for OfficeFactsFailedAndWaitingStore {
        fn query(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            let proj = "/workspace/demo-office";
            let bkey = format!("1:{}", sha256_hex(proj.as_bytes()));
            match operation {
                "record.list" => {
                    let ns = payload
                        .get("namespace")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if ns == COORDINATION_BINDING_NAMESPACE {
                        return Ok(json!([{
                            "key": bkey,
                            "version": 1,
                            "value": {
                                "user_id": 1,
                                "projectPath": proj,
                                "conversationId": "lead-wait"
                            }
                        }]));
                    }
                    if ns == WORKER_ASSIGNMENT_NAMESPACE {
                        return Ok(json!([
                            {
                                "key": "1:asgn-fail-open",
                                "version": 1,
                                "value": {
                                    "owner": 1,
                                    "assignment_id": "asgn-fail-open",
                                    "worker_conversation_id": "worker-fail-open",
                                    "parent_conversation_id": "lead-wait",
                                    "project_path": proj,
                                    "status": "failed"
                                }
                            },
                            {
                                "key": "1:asgn-fail-dismissed",
                                "version": 2,
                                "value": {
                                    "owner": 1,
                                    "assignment_id": "asgn-fail-dismissed",
                                    "worker_conversation_id": "worker-fail-dismissed",
                                    "parent_conversation_id": "lead-wait",
                                    "project_path": proj,
                                    "status": "failed",
                                    "review_status": "dismissed"
                                }
                            }
                        ]));
                    }
                    Ok(json!([]))
                }
                "conversation.get" => {
                    let cid = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
                    if cid == "lead-wait" {
                        return Ok(json!({
                            "metadata": {
                                "id": "lead-wait",
                                "settings": { "projectPath": proj }
                            }
                        }));
                    }
                    Ok(Value::Null)
                }
                "worker_job.active.list" => Ok(json!([
                    {
                        "user_id": 1,
                        "conversation_id": "lead-wait",
                        "task_id": "conversation-attempt:att-wait-1",
                        "status": "waiting_human"
                    }
                ])),
                _ => Ok(Value::Null),
            }
        }

        fn command(
            &self,
            _operation: &str,
            _payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            Ok(Value::Null)
        }
    }

    #[tokio::test]
    async fn office_facts_keeps_waiting_human_leads_and_surfaces_unreviewed_failed_workers() {
        let routes = NativeRoutes::with_store(Arc::new(OfficeFactsFailedAndWaitingStore));
        let proj = read_office_facts(&routes, 1).await.expect("office facts");

        // waiting_human lead must remain visible in busy facts.
        let busy_lead = proj
            .busy
            .facts
            .get("busy:lead-wait")
            .expect("waiting_human lead must not be hidden");
        assert_eq!(busy_lead["conversationId"], json!("lead-wait"));

        // Unreviewed failed worker emits a blocked assignment_result report fact; dismissed one does not.
        let fail_fact = proj
            .reports
            .facts
            .get("result:asgn-fail-open:1")
            .expect("unreviewed failed worker fact must be present");
        assert_eq!(fail_fact["conversationId"], json!("worker-fail-open"));
        assert_eq!(fail_fact["reportKind"], json!("blocked"));
        assert_eq!(fail_fact["unread"], json!(true));
        assert!(!proj
            .reports
            .facts
            .contains_key("result:asgn-fail-dismissed:1"));
    }
}
