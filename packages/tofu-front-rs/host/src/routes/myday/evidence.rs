//! Resolve My Day Worker evidence through the selected owner-scoped dispatch store.

use super::*;
use std::collections::HashSet;
use tofu_business_domains::myday::{dispatch, goal_view, MyDayState};
use tofu_project::dispatch_repo_ext::{seg_key, seg_validate_head};

// limits.pageRows in contracts/project_dispatch_storage_v2.json.
const DISPATCH_STORAGE_PAGE_ROWS: usize = 64;

pub(super) struct Cohort {
    pub rows: Vec<Value>,
    pub settled: bool,
}

fn integrity() -> RouteStorageError {
    RouteStorageError::new(
        "database_integrity",
        "Invalid My Day dispatch evidence",
        false,
        None,
        None,
    )
}

async fn get(
    store: &RouteStore,
    owner: i64,
    project: &str,
    collection: &str,
    id: &str,
) -> Result<Value, RouteStorageError> {
    let payload =
        json!({ "user_id":owner, "project_path":project, "collection":collection, "id":id });
    store
        .query("project.dispatch.get", payload.as_object().unwrap().clone())
        .await
}

fn matches_source(row: &Value, source: &str) -> bool {
    row["request"]["delegation"]["attemptId"].as_str() == Some(source)
        && row["request"]["profile"]["mode"].as_str() != Some("coordinator")
}

async fn segmented(
    store: &RouteStore,
    owner: i64,
    project: &str,
    source: &str,
) -> Result<Cohort, RouteStorageError> {
    let prefix = format!("assignments:source:{}:", seg_key(source));
    let mut after = String::new();
    let mut rows = Vec::new();
    let mut ids = HashSet::new();
    loop {
        let payload = json!({ "user_id":owner, "project_path":project, "collection":"indexes",
            "prefix":prefix, "after_key":after, "limit":DISPATCH_STORAGE_PAGE_ROWS });
        let page = store
            .query(
                "project.dispatch.list",
                payload.as_object().unwrap().clone(),
            )
            .await?;
        let entries = page.as_array().ok_or_else(integrity)?;
        for entry in entries {
            let key = entry["key"]
                .as_str()
                .filter(|key| *key > after.as_str())
                .ok_or_else(integrity)?;
            let id = entry["value"]["id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .ok_or_else(integrity)?;
            if !ids.insert(id.to_owned()) {
                return Err(integrity());
            }
            let stored = get(store, owner, project, "assignments", &seg_key(id)).await?;
            let record = &stored["value"]["record"];
            if record["id"].as_str() != Some(id)
                || record["request"]["delegation"]["attemptId"].as_str() != Some(source)
            {
                return Err(integrity());
            }
            if matches_source(record, source) {
                rows.push(record.clone());
            }
            after = key.to_owned();
        }
        if entries.len() < DISPATCH_STORAGE_PAGE_ROWS {
            break;
        }
    }
    let settlement = get(store, owner, project, "settlements", &seg_key(source)).await?;
    if !settlement.is_null()
        && settlement["value"]["record"]["sourceAttemptId"].as_str() != Some(source)
    {
        return Err(integrity());
    }
    Ok(Cohort {
        rows,
        settled: !settlement.is_null(),
    })
}

pub(super) async fn cohort(
    store: &RouteStore,
    owner: i64,
    project: &str,
    source: &str,
) -> Result<Cohort, RouteStorageError> {
    let head = get(store, owner, project, "head", "root").await?;
    let state = &head["value"]["state"];
    if state.get("format").is_some() {
        seg_validate_head(
            &head,
            owner,
            project,
            DISPATCH_STORAGE_FORMAT,
            DISPATCH_CUTOVER_FORMAT,
        )
        .map_err(|_| integrity())?;
        if matches!(state["phase"].as_str(), Some("ready" | "copied")) {
            return segmented(store, owner, project, source).await;
        }
    }
    let payload = json!({"namespace":DISPATCH_LEGACY_NAMESPACE, "key":format!("{owner}:{}",seg_key(project)),"user_id":owner});
    let stored = store
        .query("record.get", payload.as_object().unwrap().clone())
        .await?;
    if stored.is_null() {
        return Ok(Cohort {
            rows: Vec::new(),
            settled: false,
        });
    }
    let value = &stored["value"];
    let document = if value["format"].as_str() == Some(DISPATCH_CUTOVER_FORMAT) {
        &value["original"]
    } else {
        value
    };
    let assignments = document["assignments"].as_array().ok_or_else(integrity)?;
    let rows = assignments
        .iter()
        .filter(|row| matches_source(row, source))
        .cloned()
        .collect();
    let settled = document["coordinatorSettlements"]
        .as_array()
        .is_some_and(|settlements| {
            settlements
                .iter()
                .any(|entry| entry["sourceAttemptId"].as_str() == Some(source))
        });
    Ok(Cohort { rows, settled })
}

pub(super) async fn busy(store: &RouteStore, owner: i64) -> Result<Vec<Value>, RouteStorageError> {
    let payload = json!({ "user_id":owner, "task_kinds":["conversation-attempt"] });
    let active = store
        .query(
            "worker_job.active.list",
            payload.as_object().unwrap().clone(),
        )
        .await?;
    Ok(active
        .as_array()
        .ok_or_else(integrity)?
        .iter()
        .filter_map(|job| {
            (job["userId"].as_i64() == Some(owner) && job["status"].as_str() == Some("running"))
                .then(|| job["conversationId"].as_str())
                .flatten()
                .map(|id| json!(id))
        })
        .collect())
}

pub(super) async fn project_goal(
    store: &RouteStore,
    owner: i64,
    goal: &Map<String, Value>,
    busy: Option<&[Value]>,
    decomposing: bool,
) -> Value {
    let goal = Value::Object(goal.clone());
    let link = &goal["link"];
    if link.is_null() {
        return goal_view(&goal, None, decomposing);
    }
    let mut request = json!({"available":false,"settled":false,"workers":[],"reason":"Worker evidence is unavailable"});
    if let Some(busy) = busy {
        if let Ok((workers, settled)) = linked_workers(store, owner, link, busy).await {
            request = json!({"available":true,"settled":settled,"workers":workers,"reason":null});
        }
    }
    goal_view(&goal, Some(&request), decomposing)
}

pub(super) async fn linked_workers(
    store: &RouteStore,
    owner: i64,
    link: &Value,
    busy: &[Value],
) -> Result<(Vec<Value>, bool), RouteStorageError> {
    let field = |key| {
        link[key]
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or_else(integrity)
    };
    let mut cohort = cohort(
        store,
        owner,
        field("projectPath")?,
        field("sourceAttemptId")?,
    )
    .await?;
    let coordinator = field("coordinatorId")?;
    cohort
        .rows
        .retain(|row| row["request"]["coordinatorId"].as_str() == Some(coordinator));
    let workers = dispatch(
        &mut MyDayState,
        "myday_evidence_worker_evidence",
        &json!({"rows":cohort.rows,"busy":busy}),
    )
    .map_err(|_| integrity())?;
    let Value::Array(workers) = workers else {
        return Err(integrity());
    };
    Ok((workers, cohort.settled))
}
