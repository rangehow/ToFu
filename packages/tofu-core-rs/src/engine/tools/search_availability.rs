//! Structured `capability_availability` diagnostics for `search_tools`.
//!
//! Shares the exact role-exclusion predicate with `effective_search_catalog` so
//! when a model searches for a real built-in Tofu tool that is absent due to
//! user `disabledTools`, Plan Mode, session role, or workspace constraints,
//! `search_tools` reports structured `capability_availability` and clears the
//! explained tool from `missing_name` / `missing_names` without disclosing
//! callable schemas or relaxing execution authority.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};

use crate::tools_catalog::tool_lifecycle;

use super::{surface, tool_role_policy};
use tool_role_policy::SessionRole;

pub(super) fn is_role_excluded_for_unspecified(name: &str) -> bool {
    name.starts_with("watchdog_")
        || name.starts_with("pd_dag_")
        || name.starts_with("router_")
        || matches!(
            name,
            "report_to_user"
                | "update_task_progress"
                | "delegate_project_work"
                | "get_project_workers"
                | "get_project_assignment"
                | "dispatch_project_assignment"
                | "cancel_project_work"
                | "review_project_work"
                | "finish_project_request"
                | "admit_dag"
                | "topology_board"
                | "verify_dag_node"
                | "evaluate_decision_proposal"
                | "resolve_decision_proposal"
                | "emit_scoped_directive"
                | "revoke_scoped_directive"
                | "rework_decision_memo"
                | "get_router_projects"
                | "get_coordinator_task_boards"
                | "route_to_project"
                | "list_project_leads"
                | "repair_project"
                | "send_project_message"
                | "get_project_messages"
                | "consider_project_message"
                | "integration_checkpoint"
                | "integration_submit"
        )
}

pub(super) struct PolicyAvailabilityContext<'a> {
    pub(super) session_role: SessionRole,
    pub(super) dag_read_only: bool,
    pub(super) disabled_rules: &'a [String],
    pub(super) plan_mode_soft_revoked: &'a HashSet<String>,
}

fn explain_policy_excluded_tool(
    ctx: &PolicyAvailabilityContext<'_>,
    raw_name: &str,
) -> Option<Value> {
    let canonical = raw_name
        .trim()
        .trim_start_matches('+')
        .trim()
        .to_ascii_lowercase();
    if canonical.is_empty()
        || !surface::all_tool_specifications_ref().contains_key(canonical.as_str())
    {
        return None;
    }
    let make_row = |capability: &str,
                    namespace: String,
                    reason_code: &str,
                    message: String,
                    recovery_hint: &str| {
        json!({
            "capability": capability,
            "namespace": namespace,
            "available": false,
            "reason_code": reason_code,
            "tool_name": canonical,
            "matched_tools": [canonical],
            "message": message,
            "recovery_hint": recovery_hint,
        })
    };

    if ctx.plan_mode_soft_revoked.contains(canonical.as_str()) {
        return Some(make_row(
            "plan_mode_policy",
            surface::tool_namespace_for_name(&canonical),
            "tool_blocked_in_plan_mode",
            format!(
                "Tool '{canonical}' is unavailable while Plan Mode (read-only) is active in this conversation."
            ),
            "Inspect files and produce a plan without mutating files or running mutating commands until Plan Mode is turned off. Do not search for this tool again while Plan Mode is active.",
        ));
    }

    if tool_role_policy::human_gate_refusal(ctx.session_role).is_some()
        && tool_role_policy::HUMAN_GATE_TOOLS.contains(&canonical.as_str())
    {
        return Some(make_row(
            "session_role_policy",
            surface::tool_namespace_for_name(&canonical),
            "tool_unavailable_for_session_role",
            format!(
                "Tool '{canonical}' is unavailable in autonomous {:?} sessions.",
                ctx.session_role
            ),
            "Resolve engineering choices within your assigned scope or report blockers in your structured result instead of invoking human-gate tools. Do not search for this tool again in this session.",
        ));
    }

    if ctx.session_role.is_coordination_role() && surface::is_direct_execution_tool(&canonical) {
        return Some(make_row(
            "session_role_policy",
            surface::tool_namespace_for_name(&canonical),
            "tool_unavailable_for_session_role",
            format!(
                "Tool '{canonical}' is not executable in dispatch-only {:?} sessions.",
                ctx.session_role
            ),
            "Delegate direct file, shell, build, or media execution to a Project Worker via delegate_project_work. Do not search for this tool again in this session.",
        ));
    }

    if ctx.session_role == SessionRole::TaskWorkerL2
        && ctx.dag_read_only
        && !tool_role_policy::dag_worker_tool(&canonical, false)
    {
        return Some(make_row(
            "session_role_policy",
            surface::tool_namespace_for_name(&canonical),
            "tool_unavailable_for_session_role",
            format!("Tool '{canonical}' is unavailable in this read-only Worker assignment."),
            "Use read-only inspection tools (read_file, grep_search, glob, git_diff, git_log, repo_map, code_symbols) and report verified findings without mutating the workspace. Do not search for this tool again in this session.",
        ));
    }

    if ctx.session_role == SessionRole::Unspecified && is_role_excluded_for_unspecified(&canonical)
    {
        if matches!(
            canonical.as_str(),
            "integration_checkpoint" | "integration_submit"
        ) {
            return Some(make_row(
                "session_role_policy",
                "project".to_owned(),
                "tool_unavailable_for_session_role",
                format!(
                    "Tool '{canonical}' is only available to delegated Project Workers bound to a managed worker worktree, not in an interactive chat session."
                ),
                "Commit changes in your git worktree with git commit (via run_command) and land verified commits with tofu-project-cli land <branch> --into <checkout>. Do not search for this tool again in this session.",
            ));
        }
        let hint = if matches!(
            canonical.as_str(),
            "delegate_project_work"
                | "dispatch_project_assignment"
                | "get_project_workers"
                | "get_project_assignment"
                | "review_project_work"
                | "cancel_project_work"
        ) {
            "For parallel sub-tasks inside an interactive session, use spawn_agents (with poll / get_agent_result / manage_agents). Do not search for this tool again in this session."
        } else {
            "Proceed with your interactive workspace tools (or spawn_agents for parallel sub-tasks). Do not search for this tool again in this session."
        };
        return Some(make_row(
            "session_role_policy",
            surface::tool_namespace_for_name(&canonical),
            "tool_unavailable_for_session_role",
            format!(
                "Tool '{canonical}' is reserved for Project Coordinator, Global Router, or Watchdog sessions, not ordinary interactive chat sessions."
            ),
            hint,
        ));
    }

    if ctx.session_role == SessionRole::TaskWorkerL2
        && !ctx.dag_read_only
        && matches!(
            canonical.as_str(),
            "integration_checkpoint" | "integration_submit"
        )
    {
        return Some(make_row(
            "workspace_policy",
            "project".to_owned(),
            "tool_unavailable_for_workspace",
            format!(
                "Tool '{canonical}' requires a Git worktree workspace and is unavailable in this non-Git workspace."
            ),
            "Complete and verify your changes directly in the assigned workspace without calling integration_checkpoint. Do not search for this tool again in this session.",
        ));
    }

    None
}

pub(super) fn apply_search_availability(
    ctx: &PolicyAvailabilityContext<'_>,
    query: &str,
    describe: &str,
    namespace: &str,
    namespace_by_name: &Map<String, Value>,
    res: &mut Value,
) {
    let mut availability_rows: Vec<Value> = Vec::new();
    let mut explained_names: HashSet<String> = HashSet::new();
    let mut seen_avail_keys: HashSet<(String, String)> = HashSet::new();

    if !ctx.disabled_rules.is_empty() {
        let ns_hashmap: HashMap<String, String> = namespace_by_name
            .iter()
            .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned())))
            .collect();
        let avail_query = if !describe.trim().is_empty() {
            describe
        } else {
            query
        };
        for row in tool_lifecycle::disabled_tool_search_availability(
            avail_query,
            namespace,
            ctx.disabled_rules,
            ctx.disabled_rules,
            &ns_hashmap,
        ) {
            if let Some(tn) = row.get("tool_name").and_then(Value::as_str) {
                explained_names.insert(tn.to_ascii_lowercase());
            }
            if let Some(arr) = row.get("matched_tools").and_then(Value::as_array) {
                for entry in arr {
                    if let Some(name) = entry.as_str() {
                        explained_names.insert(name.to_ascii_lowercase());
                    }
                }
            }
            let reason = row
                .get("reason_code")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let tool_key = row
                .get("tool_name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            if seen_avail_keys.insert((reason, tool_key)) {
                availability_rows.push(row);
            }
        }
    }

    let mut missing_candidates: Vec<String> = Vec::new();
    if let Some(single) = res.get("missing_name").and_then(Value::as_str) {
        missing_candidates.push(single.to_owned());
    }
    if let Some(arr) = res.get("missing_names").and_then(Value::as_array) {
        for entry in arr {
            if let Some(name) = entry.as_str() {
                missing_candidates.push(name.to_owned());
            }
        }
    }
    for candidate in &missing_candidates {
        let normalized = candidate
            .trim()
            .trim_start_matches('+')
            .trim()
            .to_ascii_lowercase();
        if normalized.is_empty() || explained_names.contains(&normalized) {
            continue;
        }
        if let Some(row) = explain_policy_excluded_tool(ctx, candidate) {
            explained_names.insert(normalized.clone());
            let reason = row
                .get("reason_code")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            if seen_avail_keys.insert((reason, normalized)) {
                availability_rows.push(row);
            }
        }
    }

    if availability_rows.is_empty() {
        return;
    }
    let Some(obj) = res.as_object_mut() else {
        return;
    };
    obj.insert(
        "capability_availability".into(),
        Value::Array(availability_rows),
    );
    let mut cleared_missing = false;
    if let Some(single) = obj
        .get("missing_name")
        .and_then(Value::as_str)
        .map(str::to_owned)
    {
        let norm = single
            .trim()
            .trim_start_matches('+')
            .trim()
            .to_ascii_lowercase();
        if explained_names.contains(&norm) {
            obj.remove("missing_name");
            cleared_missing = true;
        }
    }
    if let Some(Value::Array(arr)) = obj.get_mut("missing_names") {
        let before = arr.len();
        arr.retain(|entry| {
            let Some(name) = entry.as_str() else {
                return true;
            };
            let norm = name
                .trim()
                .trim_start_matches('+')
                .trim()
                .to_ascii_lowercase();
            !explained_names.contains(&norm)
        });
        if arr.len() < before {
            cleared_missing = true;
        }
        if arr.is_empty() {
            obj.remove("missing_names");
        }
    }
    let has_remaining_missing =
        obj.contains_key("missing_name") || obj.contains_key("missing_names");
    let has_items = obj
        .get("items")
        .and_then(Value::as_array)
        .is_some_and(|items| !items.is_empty());
    if cleared_missing && !has_remaining_missing && !has_items {
        obj.insert(
            "notice".into(),
            Value::String(
                "Requested tool(s) are unavailable under the current session policy — inspect capability_availability for the exact reason and alternative. Do not search for these names again while session policy is unchanged."
                    .to_owned(),
            ),
        );
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::super::tool_role_policy::SessionRole;
    use super::super::ProductionToolPort;

    #[test]
    fn search_tools_explains_role_and_plan_mode_excluded_builtins_via_capability_availability() {
        let dir = tempfile::tempdir().unwrap();

        // 1. Ordinary interactive chat (`SessionRole::Unspecified`):
        //    `integration_checkpoint` is a real built-in excluded by role policy,
        //    so `search_tools` returns structured `capability_availability` and
        //    clears `missing_name` instead of reporting a bare missing tool.
        let interactive =
            ProductionToolPort::new(dir.path().into(), 3, "interactive-avail", None, None);
        let ckpt = interactive.search_tools_value(&json!({"query": "integration_checkpoint"}));
        assert!(
            ckpt.get("missing_name").is_none(),
            "explained role-gated tool must clear missing_name: {ckpt}"
        );
        let ckpt_avail = ckpt["capability_availability"]
            .as_array()
            .expect("capability_availability array expected for integration_checkpoint");
        assert_eq!(ckpt_avail.len(), 1);
        assert_eq!(
            ckpt_avail[0]["reason_code"],
            "tool_unavailable_for_session_role"
        );
        assert_eq!(ckpt_avail[0]["tool_name"], "integration_checkpoint");
        assert!(ckpt_avail[0]["recovery_hint"]
            .as_str()
            .unwrap_or("")
            .contains("tofu-project-cli land"));
        assert!(
            !ckpt["notice"]
                .as_str()
                .unwrap_or("")
                .contains("refreshed on later rounds"),
            "role-policy notice must not tell model to expect tool on later rounds: {ckpt}"
        );

        // Coordinator-only tool searched in interactive chat points to `spawn_agents`.
        let del = interactive.search_tools_value(&json!({"query": "delegate_project_work"}));
        assert!(del.get("missing_name").is_none());
        assert_eq!(
            del["capability_availability"][0]["reason_code"],
            "tool_unavailable_for_session_role"
        );
        assert!(del["capability_availability"][0]["recovery_hint"]
            .as_str()
            .unwrap_or("")
            .contains("spawn_agents"));

        // Mixed batch describe: role-gated tool explained, truly unknown tool stays in `missing_names`.
        let mixed = interactive.search_tools_value(&json!({
            "describe": "integration_checkpoint,totally_nonexistent_tool_xyz"
        }));
        assert_eq!(
            mixed["missing_names"],
            json!(["totally_nonexistent_tool_xyz"])
        );
        assert_eq!(
            mixed["capability_availability"][0]["tool_name"],
            "integration_checkpoint"
        );

        // Genuinely unknown tool name still returns `missing_name` and no `capability_availability`.
        let unknown =
            interactive.search_tools_value(&json!({"query": "totally_nonexistent_tool_xyz"}));
        assert_eq!(unknown["missing_name"], "totally_nonexistent_tool_xyz");
        assert!(unknown.get("capability_availability").is_none());

        // 2. Plan Mode soft-revoked tool returns `tool_blocked_in_plan_mode` and clears `missing_name`.
        let mut plan_port = ProductionToolPort::new(dir.path().into(), 3, "plan-avail", None, None);
        plan_port.plan_mode_soft_revoked.insert("write_file".into());
        let plan_res = plan_port.search_tools_value(&json!({"query": "write_file"}));
        assert!(plan_res.get("missing_name").is_none());
        assert_eq!(
            plan_res["capability_availability"][0]["reason_code"],
            "tool_blocked_in_plan_mode"
        );

        // 3. User-disabled tool returns `tool_disabled_by_user` and clears `missing_name`.
        let mut disabled_port =
            ProductionToolPort::new(dir.path().into(), 3, "disabled-avail", None, None);
        disabled_port.disabled_rules = vec!["web_search".into()];
        disabled_port.disabled_tools.insert("web_search".into());
        let disabled_res = disabled_port.search_tools_value(&json!({"query": "web_search"}));
        assert!(disabled_res.get("missing_name").is_none());
        assert_eq!(
            disabled_res["capability_availability"][0]["reason_code"],
            "tool_disabled_by_user"
        );

        // 4. Dispatch-only Coordinator searching `run_command` gets `tool_unavailable_for_session_role`.
        let coord = ProductionToolPort::new(dir.path().into(), 3, "coord-avail", None, None)
            .with_session_role(SessionRole::ProjectCoordinatorL1);
        let coord_res = coord.search_tools_value(&json!({"query": "run_command"}));
        assert!(coord_res.get("missing_name").is_none());
        assert_eq!(
            coord_res["capability_availability"][0]["reason_code"],
            "tool_unavailable_for_session_role"
        );
        assert!(coord_res["capability_availability"][0]["recovery_hint"]
            .as_str()
            .unwrap_or("")
            .contains("delegate_project_work"));

        // 5. Read-only Worker searching `write_file` gets `tool_unavailable_for_session_role`.
        let ro_worker =
            ProductionToolPort::new(dir.path().into(), 3, "ro-worker-avail", None, None)
                .with_session_role(SessionRole::TaskWorkerL2)
                .with_dag_read_only();
        let ro_res = ro_worker.search_tools_value(&json!({"query": "write_file"}));
        assert!(ro_res.get("missing_name").is_none());
        assert_eq!(
            ro_res["capability_availability"][0]["reason_code"],
            "tool_unavailable_for_session_role"
        );
    }
}
