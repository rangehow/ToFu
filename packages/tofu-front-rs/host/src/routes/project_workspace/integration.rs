//! Integration dashboard projection from Git and the selected storage authority.

use super::*;
use tofu_core_utils::git_benchmark::{
    ic_parse_numstat, ic_parse_porcelain_z, ic_parse_worktree_inventory,
};
use tofu_project::git_lanes_engine::{
    integration_checkpoint_diff, integration_porcelain, integration_status_facts,
};
use tofu_project::workspace_meta::da_project_acceptance;

pub(super) mod repository;
pub(super) mod writer;

fn integration_owner(
    principal: Option<&AuthContext>,
    method: &Method,
    path: &str,
    request_id: &str,
) -> Result<i64, Box<Response<BoxBody>>> {
    let owner = require_owner_id(principal)
        .ok_or_else(|| Box::new(v4_unauthorized(method, path, request_id)))?;
    if principal.is_some_and(|auth| auth.tenant_id.is_some()) {
        return Err(Box::new(v4_forbidden(
            method,
            "Project integration requires the owner scope",
            path,
            request_id,
        )));
    }
    Ok(owner)
}

pub(super) async fn status(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let owner = match integration_owner(principal, method, path, request_id) {
        Ok(owner) => owner,
        Err(response) => return *response,
    };
    let explicit = query_param(query, "path").unwrap_or_default();
    let Some(project) = active_project_path_opt(&explicit) else {
        return v4_bad_request(method, "No project path is active", path, request_id);
    };
    let git = match tokio::task::spawn_blocking(move || integration_status_facts(&project)).await {
        Ok(Ok(git)) => git,
        Ok(Err(error)) => return v4_bad_request(method, &error.to_string(), path, request_id),
        Err(_) => return v4_internal_error(method, "internal_error", path, request_id),
    };
    let state = match routes
        .query(
            "integration.status",
            Map::from_iter([
                ("user_id".to_owned(), json!(owner)),
                ("project_root".to_owned(), git["root"].clone()),
            ]),
        )
        .await
    {
        Ok(state) => state,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    let execution = routes.task_execution().cloned();
    match tokio::task::spawn_blocking(move || {
        let autorun = execution.is_some_and(|port| port.integration_worker_available(owner));
        project_status(&git, &state, owner, autorun)
    })
    .await
    {
        Ok(Some(status)) => v4_json_response(method, StatusCode::OK, &status, request_id),
        Ok(None) => v4_problem_with_code(
            method,
            StatusCode::BAD_GATEWAY,
            "integration_state_invalid",
            "Integration storage returned invalid project evidence",
            path,
            request_id,
        ),
        Err(_) => v4_internal_error(method, "internal_error", path, request_id),
    }
}

fn project_status(git: &Value, state: &Value, owner: i64, autorun: bool) -> Option<Value> {
    let root = git["root"].as_str()?;
    let inventory = ic_parse_worktree_inventory(git["worktrees"].as_str()?);
    let inventory_paths: HashSet<_> = inventory
        .iter()
        .filter_map(|item| item["path"].as_str())
        .collect();
    let mut registered = HashSet::new();
    let mut counts = BTreeMap::<&str, usize>::new();
    let mut workspaces = Vec::new();
    let gate = git["integrationGate"].as_str();
    let mut unscanned = 0;
    for row in state["rows"].as_array()? {
        if row["user_id"] != owner || row["project_root"] != root {
            return None;
        }
        let workspace = row["workspace_path"].as_str()?;
        let status = row["state"].as_str()?;
        let exist = Path::new(workspace).is_dir();
        let active = matches!(
            status,
            "running" | "checkpointed" | "ready" | "integrating" | "quarantined" | "failed"
        );
        let mut dirty = json!({"modified":0,"deleted":0,"untracked":0,"total":0,"scanned":false,"timedOut":false});
        if active && exist && inventory_paths.contains(workspace) {
            if let Ok(report) = integration_porcelain(Path::new(workspace)) {
                dirty = ic_parse_porcelain_z(&report);
            }
        }
        if active && dirty["scanned"] != true {
            unscanned += 1;
        }
        registered.insert(workspace);
        *counts.entry(status).or_default() += 1;
        let origin = &row["origin"];
        let diff = active
            .then(|| {
                integration_checkpoint_diff(
                    Path::new(root),
                    row["base_sha"].as_str().unwrap_or_default(),
                    row["checkpoint_sha"].as_str().unwrap_or_default(),
                )
            })
            .and_then(Result::ok);
        // Match the existing integration status file-list bound while counting every file.
        let diffstat = ic_parse_numstat(diff.as_deref().unwrap_or_default(), 200);
        workspaces.push(json!({
            "workId":row["task_id"],"title":row["title"],"workspacePath":workspace,"exists":exist,
            "managed":row["managed"] == true || row["managed"] == 1,"state":status,
            "baseSha":row["base_sha"],"checkpointSha":row["checkpoint_sha"],"candidateSha":row["candidate_sha"],
            "error":row["error"],"origin":origin,"delivery":origin["delivery"].as_object().cloned().unwrap_or_default(),
            "conflictFiles":origin["conflict_files"].as_array().cloned().unwrap_or_default(),
            "diffstat":diffstat,"dirty":dirty,"acceptance":da_project_acceptance(row, gate),
            "createdAt":date_millis(&row["created_at"]),"updatedAt":date_millis(&row["updated_at"]),
        }));
    }
    let mut events = Vec::new();
    for row in state["events"].as_array()? {
        if row["user_id"] != owner || row["project_root"] != root {
            return None;
        }
        let detail = row["detail"].as_str().unwrap_or_default();
        // The existing integration status presentation bounds event details to 1200 characters.
        let visible: String = detail.chars().take(1200).collect();
        events.push(
            json!({"id":row["id"],"workId":row["task_id"],"kind":row["kind"],
            "message":row["message"],"detail":visible,"detailTruncated":detail != visible,
            "createdAt":date_millis(&row["created_at"])}),
        );
    }
    let dirty = ic_parse_porcelain_z(git["porcelain"].as_str()?);
    let clean = dirty["total"] == 0;
    let prunable = inventory
        .iter()
        .filter(|item| item["prunable"] == true)
        .count();
    let unregistered: Vec<_> = inventory
        .iter()
        .filter(|item| {
            item["path"]
                .as_str()
                .is_some_and(|path| !path.is_empty() && path != root && !registered.contains(path))
        })
        .collect();
    let mut warnings = Vec::new();
    if let Some(error) = git["gateError"].as_str() {
        warnings.push(error.to_owned());
    }
    if !clean {
        warnings.push("The canonical checkout has local changes".to_owned());
    }
    if unscanned != 0 {
        warnings.push(format!(
            "Current filesystem state is unavailable for {unscanned} active workspaces"
        ));
    }
    if prunable != 0 {
        warnings.push(format!(
            "{prunable} Git worktree registrations can be pruned"
        ));
    }
    Some(json!({
        "ok":true,"enabled":true,"autorun":autorun,
        "repo":{"root":root,"head":git["head"],"branch":git["branch"],"dirty":dirty,"canonicalClean":clean,
            "worktreesTotal":inventory.len(),"prunableWorktrees":prunable,"unregisteredWorktreesCount":unregistered.len(),
            "unregisteredWorktrees":unregistered.iter().take(20).collect::<Vec<_>>()},
        "refs":git["refs"],"counts":counts,"events":events,"workspaces":workspaces,
        "gates":{"testCommandConfigured":gate.is_some(),"stableCommandConfigured":git["stableGateConfigured"]},
        "warnings":warnings,
    }))
}

fn date_millis(value: &Value) -> Value {
    value
        .as_f64()
        .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
        .map_or(Value::Null, |seconds| {
            json!((seconds * 1000.0).round() as u64)
        })
}
