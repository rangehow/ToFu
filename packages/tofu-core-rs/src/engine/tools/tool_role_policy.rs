#![forbid(unsafe_code)]
//! Role policy for the native agent harness: who may ask a human, and which
//! sessions pulse the DAG worker lease on every tool completion.
//!
//! Responsibility: encode the three-tier autonomy rule at the tool boundary.
//! `TaskWorkerL2` workers may never open a human question (the kernel refuses
//! the tool before entry and the schemas are not offered to them);
//! `ProjectCoordinatorL1` questions are routed through the decision gate;
//! `L0`/unspecified sessions keep their existing behavior.
//!
//! The DAG pulse is a non-blocking port: a tool completion calls
//! [`DagPulseSink::record_tool_step`] synchronously and the sink must return
//! immediately (usually by queueing). The sink resolves the node by the
//! worker conversation id, so the harness never needs the DAG topology here.

/// The session's actor role in the multi-level autonomy model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionRole {
    GlobalRouterL0,
    AttendedCoordinator,
    ProjectCoordinatorL1,
    Watchdog,
    TaskWorkerL2,
    /// Legacy/unknown sessions: the historical interactive behavior is kept.
    Unspecified,
}

impl SessionRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::GlobalRouterL0 => "global_router_l0",
            Self::AttendedCoordinator => "attended_project_coordinator",
            Self::ProjectCoordinatorL1 => "project_coordinator_l1",
            Self::Watchdog => "watchdog",
            Self::TaskWorkerL2 => "task_worker_l2",
            Self::Unspecified => "unspecified",
        }
    }

    /// Resolve the role from an explicit label plus the durable fact that the
    /// task is bound to a DAG node. An explicitly labelled session wins; a
    /// task carrying a DAG node id is an L2 worker even if the label is
    /// missing, so the gate cannot be bypassed by omitting the field.
    pub fn resolve(explicit: Option<&str>, bound_to_dag_node: bool) -> Self {
        match explicit.map(str::trim).filter(|raw| !raw.is_empty()) {
            Some(raw) => Self::parse(raw),
            None if bound_to_dag_node => Self::TaskWorkerL2,
            None => Self::Unspecified,
        }
    }

    /// Resolve the effective role from explicit `sessionRole`, DAG / delegated
    /// worker bindings, and bound Coordinator / Global Router / Watchdog scopes.
    pub fn resolve_from_config(
        config: &serde_json::Map<String, serde_json::Value>,
        data_root: Option<&std::path::Path>,
        owner_user_id: u64,
    ) -> Self {
        let explicit = config
            .get("sessionRole")
            .or_else(|| config.get("session_role"))
            .and_then(serde_json::Value::as_str);
        let bound_to_dag = config
            .get("dagNodeId")
            .or_else(|| config.get("dag_node_id"))
            .and_then(serde_json::Value::as_str)
            .is_some_and(|id| !id.trim().is_empty());
        let bound_to_worker = config
            .get("_delegatedWorkerScope")
            .is_some_and(serde_json::Value::is_object);
        let parsed = Self::resolve(explicit, bound_to_dag || bound_to_worker);
        if parsed != Self::Unspecified {
            return parsed;
        }
        let coord_project = config
            .get(tofu_contracts::coordinator_report::ATTEMPT_SCOPE)
            .and_then(|scope| scope.get("projectPath"))
            .and_then(serde_json::Value::as_str);
        if let Some(project_path) = coord_project {
            if let Some(root) = data_root {
                let path = std::path::Path::new(project_path);
                let canonical_path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
                let router_home = root.join("router").join(owner_user_id.to_string());
                let canonical_router = router_home
                    .canonicalize()
                    .unwrap_or_else(|_| router_home.clone());
                let watchdog_home = router_home.join(".tofu-watchdog");
                let canonical_watchdog = watchdog_home
                    .canonicalize()
                    .unwrap_or_else(|_| watchdog_home.clone());
                if path == router_home || canonical_path == canonical_router {
                    return Self::GlobalRouterL0;
                }
                if path == watchdog_home || canonical_path == canonical_watchdog {
                    return Self::Watchdog;
                }
            }
            if config.get("_globalRouter") == Some(&serde_json::Value::Bool(true)) {
                return Self::GlobalRouterL0;
            }
            if config.get("_watchdog") == Some(&serde_json::Value::Bool(true)) {
                return Self::Watchdog;
            }
            if config.get("dagCoordinatorWake") == Some(&serde_json::Value::Bool(true)) {
                return Self::ProjectCoordinatorL1;
            }
            if config
                .get("_conversationExecutionIdentity")
                .and_then(|v| v.get("attended"))
                == Some(&serde_json::Value::Bool(true))
            {
                return Self::AttendedCoordinator;
            }
            return Self::ProjectCoordinatorL1;
        }
        Self::Unspecified
    }

    /// Parse an explicit role label. Unknown labels fall back to
    /// `Unspecified` so a typo never silently grants an L2 worker the human
    /// gate; callers that must be strict compare the result themselves.
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "global_router_l0" | "l0" | "global_router" => Self::GlobalRouterL0,
            "attended_project_coordinator" | "attended_coordinator" => Self::AttendedCoordinator,
            "project_coordinator_l1" | "l1" | "project_coordinator" => Self::ProjectCoordinatorL1,
            "watchdog" | "router_watchdog" => Self::Watchdog,
            "task_worker_l2" | "l2" | "task_worker" => Self::TaskWorkerL2,
            _ => Self::Unspecified,
        }
    }

    pub fn is_coordination_role(self) -> bool {
        matches!(
            self,
            Self::GlobalRouterL0
                | Self::AttendedCoordinator
                | Self::ProjectCoordinatorL1
                | Self::Watchdog
        )
    }
}

/// Tools that block on a human answer. They are physically absent from an L2
/// worker's schema set and refused before entry even if a caller names them.
pub const HUMAN_GATE_TOOLS: [&str; 4] = [
    "ask_human",
    "ask_user_question",
    "request_approval",
    "request_user_decision",
];

pub const L2_HUMAN_GATE_REFUSAL: &str =
    "TaskWorkerL2 is forbidden from asking a human. Resolve engineering details yourself and, \
     if a decision is truly needed, report the concrete options to your ProjectCoordinatorL1, \
     who routes them through the decision gate.";

pub const L1_HUMAN_GATE_REFUSAL: &str =
    "ProjectCoordinatorL1 cannot open a blocking human request. Route it through \
     router.decision.evaluate: Tier1 engineering decides in place, Tier2 proceeds with a \
     reversible decision memo, and only a Tier3 redline suspends the node with a TTL, a \
     timeout fallback, the DAG revision and the context fingerprint.";

pub const WATCHDOG_HUMAN_GATE_REFUSAL: &str =
    "Watchdog is a monitor and never opens a blocking human request. Notify the Global Router \
     with watchdog_notify_router when owner intervention is needed.";

/// `Some(message)` when this role may never open the legacy blocking human
/// gate. L2 has no path to a human at all; L1 must use the decision gate so a
/// question is never an indefinite zombie card; Watchdog notifies Global Router.
pub fn human_gate_refusal(role: SessionRole) -> Option<&'static str> {
    match role {
        SessionRole::TaskWorkerL2 => Some(L2_HUMAN_GATE_REFUSAL),
        SessionRole::ProjectCoordinatorL1 => Some(L1_HUMAN_GATE_REFUSAL),
        SessionRole::Watchdog => Some(WATCHDOG_HUMAN_GATE_REFUSAL),
        SessionRole::GlobalRouterL0
        | SessionRole::AttendedCoordinator
        | SessionRole::Unspecified => None,
    }
}

/// Remove human-gate tools from a schema map for a role that cannot use them.
pub fn prune_human_gate_schemas(
    role: SessionRole,
    schemas: &mut std::collections::HashMap<String, serde_json::Value>,
) -> usize {
    if human_gate_refusal(role).is_none() {
        return 0;
    }
    HUMAN_GATE_TOOLS
        .iter()
        .filter(|name| schemas.remove(**name).is_some())
        .count()
}

/// Single-authority native capability matrix for scoped DAG / delegated workers.
///
/// Invariant: every tool advertised to a read-only `TaskWorkerL2` (`can_write == false`)
/// in `surface.rs` / `agent_runner.rs` MUST satisfy `dag_worker_tool(name, false)`, and
/// `ProductionToolPort::check_tool_admission` enforces this exact predicate (including
/// recursively on every child call dispatched via `execute` / `execute_tools` /
/// `execute_program`, while `code_symbols` and `project_memory` enforce read-only mode
/// internally when `dag_read_only` is set).
pub fn dag_worker_tool(name: &str, can_write: bool) -> bool {
    matches!(
        name,
        "read_file"
            | "read_files"
            | "list_files"
            | "glob"
            | "find_files"
            | "grep_search"
            | "search_files"
            | "repo_map"
            | "code_symbols"
            | "workspace_diff"
            | "git_status"
            | "git_diff"
            | "git_log"
            | "git_show"
            | "search_tools"
            | "execute"
            | "execute_tools"
            | "execute_program"
            | "resource_brief"
            | "web_fetch"
            | "fetch_url"
            | "web_search"
            | "project_memory"
            | "todo_write"
            | "todo_list"
            | "store_artifact"
            | "read_artifact"
            | "list_artifacts"
            | "spawn_agents"
            | "get_agent_result"
            | "manage_agents"
            | "poll"
            | "search_memories"
            | "knowledge_search"
            | "search_knowledge"
            | "knowledge_get"
            | "knowledge_list"
            | "recall_span"
            | "rule_board"
            | "resource_query"
            | "inspect_image"
            | "inspect_video"
            | "slides_plan"
            | "slides_qa"
            | "slides_import"
            | "cinema_analyze_reference"
            | "cinema_check_clip"
            | "cinema_audio_analyze"
            | "cinema_cost_quote"
            | "cinema_taste_summary"
            | "motion_video_env_check"
            | "motion_video_storyboard_check"
            | "motion_video_check"
            | "motion_video_probe"
            | "paper_audit"
            | "paper_check"
            | "paper_citation_audit"
            | "paper_cite_search"
            | "paper_layout"
            | "paper_propose_edits"
            | "paper_scaffold"
            | "paper_review"
            | "paper_read"
            | "venue_submission_policy"
            | "browser_preview_page"
    ) || (can_write
        && matches!(
            name,
            "write_file"
                | "edit_file"
                | "multi_edit"
                | "delete_file"
                | "move_file"
                | "apply_patch"
                | "run_command"
                | "kill"
                | "workspace_checkpoint"
                | "workspace_rewind"
                | "integration_checkpoint"
                | "integration_submit"
                | "resource_storage"
                | "resource_execute"
                | "produce_slides"
                | "slides_workshop"
                | "edit_slides"
                | "patch_slides"
                | "restyle_slides"
                | "revert_slides"
                | "slides_to_video"
                | "edit_video"
                | "revert_video"
                | "motion_video_render"
                | "motion_video_concat"
                | "motion_video_narrate"
                | "motion_video_mux"
                | "paper_frame"
                | "paper_switch_venue"
                | "paper_figure"
                | "paper_table"
                | "paper_algorithm"
                | "paper_compile"
                | "paper_build"
                | "paper_cite_insert"
                | "paper_import_arxiv"
                | "browser_download_url_to_server"
                | "cinema_lock_anchor"
                | "cinema_prepare_first_frame"
                | "cinema_retime_clip"
                | "cinema_render_cutlist"
                | "cinema_mux_av"
                | "cinema_compare_versions"
                | "cinema_compose_showcase"
                | "cinema_score_render"
                | "cinema_blender_render"
                | "generate_image"
                | "generate_video"
                | "generate_music"
                | "generate_audio_stem"
                | "generate_speech"
                | "produce_report"
        ))
}

/// One tool-completion pulse for the DAG worker lease.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolStepPulse {
    pub owner_user_id: u64,
    pub conversation_id: String,
    pub task_id: String,
    pub tool_name: String,
    pub is_error: bool,
}

/// Non-blocking sink for DAG step pulses. Implementations must return quickly
/// and must never fail the tool call: a lost pulse is recovered by the
/// three-minute lease and the watchdog sweep, never by blocking a model turn.
pub trait DagPulseSink: Send + Sync {
    fn record_tool_step(&self, pulse: &ToolStepPulse);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[test]
    fn l0_and_unspecified_keep_the_gate_while_l2_and_l1_are_refused() {
        for role in [SessionRole::GlobalRouterL0, SessionRole::Unspecified] {
            assert!(human_gate_refusal(role).is_none(), "{role:?}");
        }
        assert_eq!(
            human_gate_refusal(SessionRole::TaskWorkerL2),
            Some(L2_HUMAN_GATE_REFUSAL)
        );
        assert!(L2_HUMAN_GATE_REFUSAL.contains("ProjectCoordinatorL1"));
        assert_eq!(
            human_gate_refusal(SessionRole::ProjectCoordinatorL1),
            Some(L1_HUMAN_GATE_REFUSAL)
        );
        assert!(L1_HUMAN_GATE_REFUSAL.contains("router.decision.evaluate"));
        assert!(L1_HUMAN_GATE_REFUSAL.contains("Tier3"));

        for role in [SessionRole::TaskWorkerL2, SessionRole::ProjectCoordinatorL1] {
            let mut schemas: HashMap<String, serde_json::Value> = HUMAN_GATE_TOOLS
                .iter()
                .map(|name| ((*name).to_owned(), json!({"name": name})))
                .chain([("read_file".to_owned(), json!({"name": "read_file"}))])
                .collect();
            assert_eq!(
                prune_human_gate_schemas(role, &mut schemas),
                HUMAN_GATE_TOOLS.len(),
                "{role:?}"
            );
            assert_eq!(schemas.len(), 1);
            assert!(schemas.contains_key("read_file"));
        }

        let mut l0: HashMap<String, serde_json::Value> = HUMAN_GATE_TOOLS
            .iter()
            .map(|name| ((*name).to_owned(), json!({})))
            .collect();
        assert_eq!(
            prune_human_gate_schemas(SessionRole::GlobalRouterL0, &mut l0),
            0
        );
        assert_eq!(l0.len(), HUMAN_GATE_TOOLS.len());
    }

    #[test]
    fn a_dag_bound_task_is_an_l2_worker_even_without_an_explicit_label() {
        assert_eq!(SessionRole::resolve(None, true), SessionRole::TaskWorkerL2);
        assert_eq!(
            SessionRole::resolve(Some("  "), true),
            SessionRole::TaskWorkerL2
        );
        assert_eq!(SessionRole::resolve(None, false), SessionRole::Unspecified);
        // An explicit label always wins (a coordinator may inspect a node).
        assert_eq!(
            SessionRole::resolve(Some("project_coordinator_l1"), true),
            SessionRole::ProjectCoordinatorL1
        );
    }

    #[test]
    fn role_labels_round_trip_and_unknown_labels_stay_unspecified() {
        assert_eq!(SessionRole::parse("L2"), SessionRole::TaskWorkerL2);
        assert_eq!(
            SessionRole::parse("project_coordinator_l1"),
            SessionRole::ProjectCoordinatorL1
        );
        assert_eq!(
            SessionRole::parse("global_router_l0"),
            SessionRole::GlobalRouterL0
        );
        assert_eq!(SessionRole::parse("typo"), SessionRole::Unspecified);
        assert_eq!(SessionRole::TaskWorkerL2.as_str(), "task_worker_l2");
    }

    #[test]
    fn resolve_from_config_distinguishes_router_watchdog_and_coordinators() {
        let data_root = std::path::Path::new("/srv/tofu/data");
        let router_cfg = serde_json::json!({
            tofu_contracts::coordinator_report::ATTEMPT_SCOPE: {
                "projectPath": "/srv/tofu/data/router/1"
            }
        });
        assert_eq!(
            SessionRole::resolve_from_config(router_cfg.as_object().unwrap(), Some(data_root), 1),
            SessionRole::GlobalRouterL0
        );
        let watchdog_cfg = serde_json::json!({
            tofu_contracts::coordinator_report::ATTEMPT_SCOPE: {
                "projectPath": "/srv/tofu/data/router/1/.tofu-watchdog"
            }
        });
        assert_eq!(
            SessionRole::resolve_from_config(watchdog_cfg.as_object().unwrap(), Some(data_root), 1),
            SessionRole::Watchdog
        );
        let attended_coord_cfg = serde_json::json!({
            tofu_contracts::coordinator_report::ATTEMPT_SCOPE: {
                "projectPath": "/srv/projects/demo"
            },
            "_conversationExecutionIdentity": {"attended": true}
        });
        assert_eq!(
            SessionRole::resolve_from_config(
                attended_coord_cfg.as_object().unwrap(),
                Some(data_root),
                1
            ),
            SessionRole::AttendedCoordinator
        );
        let wake_coord_cfg = serde_json::json!({
            tofu_contracts::coordinator_report::ATTEMPT_SCOPE: {
                "projectPath": "/srv/projects/demo"
            },
            "dagCoordinatorWake": true
        });
        assert_eq!(
            SessionRole::resolve_from_config(
                wake_coord_cfg.as_object().unwrap(),
                Some(data_root),
                1
            ),
            SessionRole::ProjectCoordinatorL1
        );
    }

    struct CountingSink(Arc<AtomicUsize>);

    impl DagPulseSink for CountingSink {
        fn record_tool_step(&self, pulse: &ToolStepPulse) {
            assert_eq!(pulse.owner_user_id, 7);
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn the_sink_port_is_object_safe_and_receives_the_pulse() {
        let count = Arc::new(AtomicUsize::new(0));
        let sink: Arc<dyn DagPulseSink> = Arc::new(CountingSink(Arc::clone(&count)));
        sink.record_tool_step(&ToolStepPulse {
            owner_user_id: 7,
            conversation_id: "conv".into(),
            task_id: "task".into(),
            tool_name: "write_file".into(),
            is_error: false,
        });
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }
}
