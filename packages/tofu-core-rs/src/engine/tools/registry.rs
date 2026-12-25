//! Canonical pure-Rust tool registry, parameter schemas, effect classes, and
//! domain dispatch routing for `tofu-engine serve`.
//!
//! Covers every ToFu tool category without Python `execution_host`:
//! - Filesystem & patch: `read_file`, `read_files`, `write_file`, `edit_file`,
//!   `multi_edit`, `delete_file`, `move_file`, `apply_patch`, `list_dir`,
//!   `list_files`, `glob`, `grep_search`, `search_files`
//! - Shell & git/project: `run_command`, `git_status`, `git_diff`, `git_log`,
//!   `project_*`, `worktree_*`
//! - Web & browser: `web_search`, `web_fetch`, `fetch_url`, `browser_*`
//! - Memory, scheduler, swarm, artifacts: native `storage_tools` + domain CLIs
//! - Orchestration, router, channels, knowledge, translate, skills, paper,
//!   research, slides, motion, desktop/node, MCP
//! - Interactive: `todo_write`, `todo_list`, `ask_human`, `ask_user_question`,
//!   `request_approval`
//! - Retired `tofu-pyhost` tools (`pdf_*`, `pptx_*`, `docx_*`, `doc_extract`,
//!   `plugin_*`, `trading_*`) fail closed with a clean native refusal instead
//!   of attempting to spawn a deleted Python supervisor.

#![forbid(unsafe_code)]

use std::collections::HashMap;

use serde_json::{json, Value};

use super::domain_cli::DomainKind;
use crate::engine::types::EffectClass;

/// Execution target for a registered tool name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolRoute {
    Browser,
    /// Built-in workspace filesystem, search, shell, or git adapter.
    Native,
    /// Built-in owner-scoped storage.v2 tool (`memory`, `schedule`, `swarm`, `artifact`).
    Storage,
    /// Built-in web search/fetch (`tofu_search_native` / HTTP).
    Web,
    /// Out-of-process MCP host (`tofu-mcp-host`).
    Mcp,
    /// Interactive session tool (`todo_write`, `todo_list`, `ask_human`, `request_approval`).
    Interactive,
    /// In-process pure-Rust domain tool dispatcher.
    DomainCli {
        domain: DomainKind,
        op: &'static str,
    },
    /// Legacy tool whose backing runtime (`tofu-pyhost`) has been retired;
    /// always refused before entry with an honest native diagnostic.
    Retired {
        reason: &'static str,
    },
}

/// Canonical tool metadata entry.
#[derive(Debug, Clone)]
pub struct ToolDescriptor {
    pub name: &'static str,
    pub category: &'static str,
    pub effect_class: EffectClass,
    pub route: ToolRoute,
    pub parameters_schema: Value,
}

/// Resolve the effect class (`ReadOnly` vs `Mutating`) for any known tool name.
/// Unknown tools default fail-closed to `EffectClass::Mutating`.
pub fn effect_class_for_tool(name: &str) -> EffectClass {
    match name {
        super::file_effect_inspection::NAME => EffectClass::ReadOnly,
        // Filesystem & search read-only
        "read_file"
        | "read_files"
        | "list_dir"
        | "list_files"
        | "glob"
        | "find_files"
        | "grep_search"
        | "search_files"
        | "repo_map"
        | "code_symbols"
        | "search_tools"
        // Background execution snapshots
        | "poll"
        | "check_background_command"
        // Git & project read-only
        | "git_status"
        | "git_diff"
        | "git_log"
        | "workspace_diff"
        | "project_info"
        // Web read-only
        | "web_search"
        | "web_fetch"
        | "fetch_url"
        // Browser read-only
        | "browser_snapshot"
        | "browser_inspect_form"
        | "browser_get_text"
        | "browser_screenshot"
        | "browser_tabs"
        | "browser_list_tabs"
        | "browser_read_page"
        | "browser_wait"
        | "browser_som_overlay"
        | "browser_get_cookies"
        | "browser_get_history"
        | "browser_preview_page"
        | "browser_research_page"
        | "browser_console"
        | "browser_network"
        | "browser_html"
        // Storage read-only
        | "search_memories"
        | "recall_memory"
        | "read_working_facts"
        | "schedule_list"
        | "get_agent_result"
        | "list_agents"
        | "subagent_status"
        | "read_artifact"
        | "list_artifacts"
        | "recall_span"
        | "resource_brief"
        | "resource_query"
        | "read_tool_artifact"
        // Coordinator / Global Router / Watchdog / Channel read-only
        | "get_project_workers"
        | "get_project_assignment"
        | "list_project_leads"
        | "list_conversations"
        | "get_conversation"
        | "get_conversation_status"
        | "conversations_snapshot"
        | "conversation_tail"
        | "get_project_messages"
        | "get_router_projects"
        | "get_coordinator_task_boards"
        | "router_instruction_list"
        | "channel_threads"
        | "channel_read"
        | "channel_outbox"
        | "watchdog_snapshot"
        | "topology_board"
        | "pd_dag_board_snapshot"
        // Checklist read-only
        | "todo_list"
        // Knowledge, skills, paper, research, channels, router, orchestration read-only
        | "knowledge_search"
        | "search_knowledge"
        | "knowledge_get"
        | "knowledge_list"
        | "skills_list"
        | "skills_read"
        | "paper_search"
        | "paper_read"
        | "paper_review"
        | "paper_cite"
        | "paper_cite_audit"
        | "paper_citation_audit"
        | "paper_cite_search"
        | "paper_check"
        | "paper_layout"
        | "paper_propose_edits"
        | "paper_scaffold"
        | "paper_audit"
        | "paper_panel_review"
        | "paper_novelty_audit"
        | "venue_submission_policy"
        | "research_search"
        | "research_status"
        | "channels_list"
        | "router_inspect"
        | "orchestration_status"
        | "swarm_status"
        | "desktop_status"
        | "node_status"
        // Visual inspection, slides planning/QA, & read-only cinema forensics/quoting
        | "inspect_image"
        | "inspect_video"
        | "slides_plan"
        | "slides_qa"
        | "slides_inspect"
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
        // Retired document extraction tools (retained read-only classification
        // for replay of legacy transcripts).
        | "pdf_extract"
        | "pdf_read"
        | "pdf_to_markdown"
        | "pdf_metadata"
        | "pptx_read"
        | "docx_read"
        | "doc_extract"
        // Retired plugin discovery tool
        | "plugin_list" => EffectClass::ReadOnly,
        _ => EffectClass::Mutating,
    }
}

/// Resolve the dispatch route for any registered ToFu tool name.
pub fn route_for_tool(name: &str) -> Option<ToolRoute> {
    match name {
        super::file_effect_inspection::NAME => Some(ToolRoute::Storage),
        // ── Native visual inspection, Cinema Director & budget-gated media gen ─
        "inspect_image"
        | "inspect_video"
        | "cinema_analyze_reference"
        | "cinema_lock_anchor"
        | "cinema_prepare_first_frame"
        | "cinema_check_clip"
        | "cinema_retime_clip"
        | "cinema_render_cutlist"
        | "cinema_mux_av"
        | "cinema_compare_versions"
        | "cinema_compose_showcase"
        | "cinema_audio_analyze"
        | "cinema_score_render"
        | "cinema_cost_quote"
        | "cinema_taste_summary"
        | "cinema_blender_render"
        | "motion_video_env_check"
        | "motion_video_storyboard_check"
        | "motion_video_check"
        | "motion_video_render"
        | "motion_video_probe"
        | "motion_video_concat"
        | "motion_video_narrate"
        | "motion_video_mux"
        | "generate_image"
        | "generate_video"
        | "generate_music"
        | "generate_audio_stem"
        | "generate_speech"
        | "slides_to_video" => Some(ToolRoute::Native),

        // ── Native filesystem, search, shell, patch, git, LSP, repo_map, PTC gateway ──
        "read_file" | "read_files" | "write_file" | "edit_file" | "multi_edit" | "delete_file"
        | "move_file" | "apply_patch" | "list_dir" | "list_files" | "glob" | "find_files"
        | "grep_search" | "search_files" | "repo_map" | "code_symbols"
        | "search_tools" | "execute" | "execute_tools" | "execute_program"
        | "run_command" | "poll" | "check_background_command" | "kill" | "kill_background_command"
        | "git_status" | "git_diff" | "git_log"
        | "integration_checkpoint" | "integration_submit" => {
            Some(ToolRoute::Native)
        }

        // ── Web search/fetch ──────────────────────────────────────────────────
        "web_search" | "web_fetch" | "fetch_url" | super::resource_download::NAME => Some(ToolRoute::Web),

        // ── Owner-scoped storage tools (memory, schedule, swarm, artifacts, coordination) ──
        "search_memories" | "recall_memory" | "create_memory" | "save_memory" | "update_memory"
        | "delete_memory" | "merge_memories" | "project_memory" | "read_working_facts" | "record_working_fact"
        | "schedule_create" | "schedule_list"
        | "schedule_manage" | "timer_manage" | tofu_contracts::timer_management::CREATE_NAME
        | super::device_wait::NAME | super::computer_use::NAME | super::coordinator_report::NAME | super::coordinator_board::NAME
        | "spawn_agents" | "spawn_subagent" | "get_agent_result"
        | "list_agents" | "subagent_status" | "manage_agents" | "terminate_subagent"
        | "store_artifact" | "read_artifact" | "list_artifacts" | "recall_span" | "rule_board"
        | "resource_brief" | "resource_query" | "resource_storage" | "resource_change" | "resource_execute"
        // Coordinator, Global Router, Mailbox, Watchdog, and Channel tools
        | "delegate_project_work" | "get_project_workers" | "get_project_assignment"
        | "dispatch_project_assignment" | "cancel_project_work" | "review_project_work"
        | "finish_project_request" | "request_user_decision" | "list_project_leads"
        | "repair_project" | "restart_server" | "list_conversations" | "get_conversation"
        | "get_conversation_status" | "create_conversation" | "control_conversation"
        | "conversations_snapshot" | "conversation_tail" | "conversation_create"
        | "conversation_intervene" | "conversation_watch"
        | "send_project_message" | "get_project_messages" | "consider_project_message"
        | "get_router_projects" | "get_coordinator_task_boards" | "router_project"
        | "route_to_project" | "router_portfolio"
        | "router_instruction_create" | "router_instruction_list" | "router_instruction_cancel"
        | "owner_settings" | "update_search_settings" | "router_inspect" | "router_route"
        | "channels_list" | "channel_threads" | "channel_read" | "channel_send" | "channels_send"
        | "channel_configure_thread" | "channel_subscribe" | "channel_unsubscribe"
        | "channel_outbox" | "channel_outbox_approve"
        | "watchdog_snapshot" | "watchdog_resolve_signals" | "watchdog_schedule_recheck"
        | "watchdog_message" | "watchdog_notify_router" | "watchdog_configure_review"
        | "resume_stalled_continuation" => {
            Some(ToolRoute::Storage)
        }

        // ── Interactive checklist & human gates ───────────────────────────────
        "todo_write" | "todo_list" | "ask_human" | "ask_user_question" | "request_approval" => {
            Some(ToolRoute::Interactive)
        }

        // ── MCP ───────────────────────────────────────────────────────────────
        "mcp_call" => Some(ToolRoute::Mcp),
        n if n.starts_with("mcp__") => Some(ToolRoute::Mcp),

        // ── Project info (`tofu-project`) ─────────────────────────────────────
        "project_info" => Some(ToolRoute::DomainCli {
            domain: DomainKind::Project,
            op: "project_info",
        }),

        // ── Storage-backed DAG & Three-Tier Autonomy tools ───────────────────
        "admit_dag"
        | "pd_dag_compile_and_pump"
        | "verify_dag_node"
        | "pd_dag_on_verified"
        | "topology_board"
        | "pd_dag_board_snapshot"
        | "pd_dag_park_redline"
        | "pd_dag_resolve_redline"
        | "pd_dag_cancel_directive"
        | "pd_dag_watchdog_sweep"
        | "evaluate_decision_proposal"
        | "router_decision_evaluate"
        | "resolve_decision_proposal"
        | "router_decision_resolve"
        | "emit_scoped_directive"
        | "router_directive_emit"
        | "revoke_scoped_directive"
        | "router_directive_revoke"
        | "rework_decision_memo"
        | "router_memo_rework" => Some(ToolRoute::Storage),

        // Browser automation requires the live extension owner in this process
        // (except server-side `browser_preview_page` and HTTP-first `browser_download_url_to_server`).
        "browser_navigate" | "browser_open" | "browser_click" | "browser_type"
        | "browser_scroll" | "browser_screenshot" | "browser_press_key"
        | "browser_select_option" | "browser_wait" | "browser_drag" | "browser_som_overlay"
        | "browser_snapshot" | "browser_inspect_form" | "browser_get_text" | "browser_read_page"
        | "browser_tabs" | "browser_list_tabs" | "browser_eval" | "browser_execute_js"
        | "browser_close" | "browser_close_tab" | "browser_check" | "browser_hover"
        | "browser_upload" | "browser_batch" | "browser_fill_form" | "browser_dialog"
        | "browser_devtools" | "browser_get_cookies" | "browser_get_history"
        | "browser_preview_page" | "browser_research_page" | "browser_site"
        | "browser_download_url_to_server" => {
            Some(ToolRoute::Browser)
        }

        // ── Knowledge, translate, skills ─────────────────────────────────────
        "knowledge_search" | "search_knowledge" | "knowledge_get" | "knowledge_list" => {
            Some(ToolRoute::Storage)
        }
        "knowledge_upsert" | "knowledge_write" => Some(ToolRoute::DomainCli {
            domain: DomainKind::KnowledgeStudio,
            op: "knowledge_upsert",
        }),
        "translate_text" | "translate_document" => Some(ToolRoute::DomainCli {
            domain: DomainKind::KnowledgeStudio,
            op: "translate",
        }),
        "skills_list" => Some(ToolRoute::DomainCli {
            domain: DomainKind::KnowledgeStudio,
            op: "skills_list",
        }),
        "skills_read" => Some(ToolRoute::DomainCli {
            domain: DomainKind::KnowledgeStudio,
            op: "skills_read",
        }),
        "skills_install" | "skills_manage" => Some(ToolRoute::DomainCli {
            domain: DomainKind::KnowledgeStudio,
            op: "skills_manage",
        }),

        // ── Paper & academic (`tofu-paper` + native Paper Studio) ────────────
        "paper_build"
        | "paper_frame"
        | "paper_switch_venue"
        | "paper_figure"
        | "paper_table"
        | "paper_algorithm"
        | "paper_compile"
        | "paper_audit"
        | "paper_panel_review"
        | "paper_novelty_audit"
        | "venue_submission_policy"
        | "slides_workshop" => Some(ToolRoute::Native),
        "paper_search" => Some(ToolRoute::DomainCli {
            domain: DomainKind::Paper,
            op: "paper_search",
        }),
        "paper_read" => Some(ToolRoute::DomainCli {
            domain: DomainKind::Paper,
            op: "paper_read",
        }),
        "paper_check" => Some(ToolRoute::DomainCli {
            domain: DomainKind::Paper,
            op: "paper_check",
        }),
        "paper_cite" | "paper_cite_audit" | "paper_citation_audit" => Some(ToolRoute::DomainCli {
            domain: DomainKind::Paper,
            op: "paper_citation_audit",
        }),
        "paper_cite_insert" => Some(ToolRoute::DomainCli {
            domain: DomainKind::Paper,
            op: "paper_cite_insert",
        }),
        "paper_cite_search" => Some(ToolRoute::DomainCli {
            domain: DomainKind::Paper,
            op: "paper_cite_search",
        }),
        "paper_import_arxiv" => Some(ToolRoute::DomainCli {
            domain: DomainKind::Paper,
            op: "paper_import_arxiv",
        }),
        "paper_layout" => Some(ToolRoute::DomainCli {
            domain: DomainKind::Paper,
            op: "paper_layout",
        }),
        "paper_propose_edits" => Some(ToolRoute::DomainCli {
            domain: DomainKind::Paper,
            op: "paper_propose_edits",
        }),
        "paper_scaffold" => Some(ToolRoute::DomainCli {
            domain: DomainKind::Paper,
            op: "paper_scaffold",
        }),
        "paper_review" => Some(ToolRoute::DomainCli {
            domain: DomainKind::Paper,
            op: "paper_review",
        }),
        "paper_write" => Some(ToolRoute::DomainCli {
            domain: DomainKind::Paper,
            op: "paper_write",
        }),
        "produce_paper" => Some(ToolRoute::DomainCli {
            domain: DomainKind::Paper,
            op: "paper_compile",
        }),

        // ── Research (`tofu-research`) ────────────────────────────────────────
        "produce_research"
        | "research_workspace"
        | "research_document"
        | super::response_documents::NAME
        | super::response_documents::ASSET_NAME
        | super::response_documents::RICH_RESPONSE_NAME => Some(ToolRoute::Storage),
        "research_search" => Some(ToolRoute::DomainCli {
            domain: DomainKind::Research,
            op: "research_search",
        }),
        "produce_report" => Some(ToolRoute::DomainCli {
            domain: DomainKind::Research,
            op: "produce_report",
        }),
        "research_run" | "research_plan" => Some(ToolRoute::DomainCli {
            domain: DomainKind::Research,
            op: "research_run",
        }),
        "research_status" => Some(ToolRoute::DomainCli {
            domain: DomainKind::Research,
            op: "research_status",
        }),

        // ── Slides & motion (`tofu-media-studio`) ─────────────────────────────
        "slides_plan" => Some(ToolRoute::DomainCli {
            domain: DomainKind::MediaStudio,
            op: "slides_plan",
        }),
        "slides_create" | "slides_render" | "produce_slides" => Some(ToolRoute::DomainCli {
            domain: DomainKind::MediaStudio,
            op: "slides_render",
        }),
        "edit_slides" => Some(ToolRoute::DomainCli {
            domain: DomainKind::MediaStudio,
            op: "edit_slides",
        }),
        "patch_slides" => Some(ToolRoute::DomainCli {
            domain: DomainKind::MediaStudio,
            op: "patch_slides",
        }),
        "restyle_slides" => Some(ToolRoute::DomainCli {
            domain: DomainKind::MediaStudio,
            op: "restyle_slides",
        }),
        "revert_slides" => Some(ToolRoute::DomainCli {
            domain: DomainKind::MediaStudio,
            op: "revert_slides",
        }),
        "edit_video" => Some(ToolRoute::DomainCli {
            domain: DomainKind::MediaStudio,
            op: "edit_video",
        }),
        "revert_video" => Some(ToolRoute::DomainCli {
            domain: DomainKind::MediaStudio,
            op: "revert_video",
        }),
        "slides_qa" | "slides_inspect" => Some(ToolRoute::DomainCli {
            domain: DomainKind::MediaStudio,
            op: "slides_qa",
        }),
        "slides_import" => Some(ToolRoute::DomainCli {
            domain: DomainKind::MediaStudio,
            op: "slides_import",
        }),
        "motion_plan" => Some(ToolRoute::DomainCli {
            domain: DomainKind::MediaStudio,
            op: "motion_plan",
        }),
        "motion_render" | "video_render" | "produce_video" => Some(ToolRoute::DomainCli {
            domain: DomainKind::MediaStudio,
            op: "motion_render",
        }),

        // ── Orchestration domain (`tofu-orchestration`) ───────────────────────
        "orchestration_plan" => Some(ToolRoute::DomainCli {
            domain: DomainKind::Orchestration,
            op: "orchestration_plan",
        }),
        "orchestration_run" | "orchestration_status" => Some(ToolRoute::Storage),

        // ── Retired `tofu-pyhost` Python document & plugin tools ──────────────
        "pdf_extract" | "pdf_read" | "pdf_to_markdown" | "pdf_metadata" | "pptx_read"
        | "pptx_create" | "docx_read" | "docx_create" | "doc_extract" => {
            Some(ToolRoute::Retired {
                reason: "Python document tools (tofu-pyhost) have been retired; use native Rust tools or workspace commands instead",
            })
        }
        "plugin_list" | "plugin_call" => Some(ToolRoute::Retired {
            reason: "Python plugin tools (tofu-pyhost) have been retired in the pure-Rust runtime",
        }),
        n if n.starts_with("plugin__") || n.starts_with("trading_") => Some(ToolRoute::Retired {
            reason: "Python plugin tools (tofu-pyhost) have been retired in the pure-Rust runtime",
        }),

        // Generic `<domain>__<op>` escape hatch for any pure-Rust domain CLI.
        n if n.starts_with("project__") => Some(ToolRoute::DomainCli {
            domain: DomainKind::Project,
            op: "dispatch",
        }),
        n if n.starts_with("browser__") => Some(ToolRoute::DomainCli {
            domain: DomainKind::Browser,
            op: "dispatch",
        }),
        n if n.starts_with("knowledge__") => Some(ToolRoute::DomainCli {
            domain: DomainKind::KnowledgeStudio,
            op: "dispatch",
        }),
        n if n.starts_with("paper__") => Some(ToolRoute::DomainCli {
            domain: DomainKind::Paper,
            op: "dispatch",
        }),
        n if n.starts_with("research__") => Some(ToolRoute::DomainCli {
            domain: DomainKind::Research,
            op: "dispatch",
        }),
        n if n.starts_with("media__") => Some(ToolRoute::DomainCli {
            domain: DomainKind::MediaStudio,
            op: "dispatch",
        }),
        n if n.starts_with("channels__") || n.starts_with("router__") => {
            Some(ToolRoute::DomainCli {
                domain: DomainKind::ChannelsRouter,
                op: "dispatch",
            })
        }
        n if n.starts_with("orchestration__") => Some(ToolRoute::DomainCli {
            domain: DomainKind::Orchestration,
            op: "dispatch",
        }),
        _ => None,
    }
}

/// Borrow the memoized canonical parameter schemas used by
/// `tool_repair::parse_and_repair_tool_arguments` (built once per process).
pub fn builtin_tool_schemas_ref() -> &'static HashMap<String, Value> {
    static SCHEMAS: std::sync::OnceLock<HashMap<String, Value>> = std::sync::OnceLock::new();
    SCHEMAS.get_or_init(build_builtin_tool_schemas)
}

/// Canonical parameter schemas used by `tool_repair::parse_and_repair_tool_arguments`
/// to coerce types and reject missing required parameters before effect entry.
pub fn builtin_tool_schemas() -> HashMap<String, Value> {
    builtin_tool_schemas_ref().clone()
}

fn build_builtin_tool_schemas() -> HashMap<String, Value> {
    let mut map = HashMap::new();
    #[cfg(unix)]
    map.extend(super::working_facts::tool_schemas());
    map.insert(
        "integration_checkpoint".into(),
        json!({"type":"object","properties":{"note":{"type":"string"}},"additionalProperties":false}),
    );
    map.insert(
        "integration_submit".into(),
        json!({
            "type": "object",
            "properties": {
                "summary": {"type": "string", "description": "What changed and how it was verified."},
                "branch": {"type": "string", "description": "Optional explicit branch to submit when running from the integration checkout."}
            },
            "required": ["summary"],
            "additionalProperties": false
        }),
    );
    map.insert(
        "paper_build".into(),
        json!({
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["compile", "diagnostics"]},
                "source": {"type": "string", "enum": ["overleaf"]},
                "project_id": {"type": "string", "description": "Selected 24-hex Overleaf project ID."},
                "mcp_server": {"type": "string", "description": "Connected Overleaf MCP server name."},
                "main_file": {"type": "string", "description": "Main .tex file inside the Overleaf project."},
                "path": {"type": "string"},
                "engine": {"type": "string"}
            },
            "required": [],
            "additionalProperties": false
        }),
    );
    for (name, spec) in super::browser::specifications() {
        map.insert(name.to_owned(), spec["function"]["parameters"].clone());
    }
    let read_file_params = json!({
        "type": "object",
        "properties": {
            "path": {"type": "string", "description": "Project-relative path or a tofu://workspace/ address from resource_query with the relative file path appended."},
            "start_line": {"type": "integer"},
            "end_line": {"type": "integer"},
            "limit": {"type": "integer"},
            "max_bytes": {"type": "integer"},
            "paths": {"type": "array", "items": {"type": "string"}, "description": "Batch list of file paths to read in one call."},
            "reads": {
                "type": "array",
                "description": "Batch list of {path, start_line?, end_line?, limit?, max_bytes?} entries.",
                "items": {
                    "type": "object",
                    "properties": {
                        "path": {"type": "string"},
                        "start_line": {"type": "integer"},
                        "end_line": {"type": "integer"},
                        "limit": {"type": "integer"},
                        "max_bytes": {"type": "integer"}
                    },
                    "required": ["path"]
                }
            }
        }
    });
    map.insert("read_file".into(), read_file_params.clone());
    map.insert("read_files".into(), read_file_params);
    map.insert("list_files".into(), super::search::list_files_schema());
    map.insert("glob".into(), super::search::find_files_schema());
    map.insert("find_files".into(), super::search::find_files_schema());
    map.insert("repo_map".into(), super::repo_map::repo_map_schema());
    map.insert("code_symbols".into(), super::lsp::code_symbols_schema());
    map.insert(
        "search_tools".into(),
        crate::tools_catalog::gateway_schema::search_tools_schema()["function"]["parameters"]
            .clone(),
    );
    map.insert(
        "execute".into(),
        crate::tools_catalog::gateway_schema::execute_schema(true)["function"]["parameters"]
            .clone(),
    );
    map.insert(
        "execute_tools".into(),
        crate::tools_catalog::gateway_schema::execute_tools_schema(true)["function"]["parameters"]
            .clone(),
    );
    map.insert(
        "execute_program".into(),
        crate::tools_catalog::gateway_schema::execute_program_schema()["function"]["parameters"]
            .clone(),
    );
    map.insert(
        "write_file".into(),
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "Project-relative path or a file address in a writable registered workspace (tofu://workspace/)."},
                "content": {"type": "string"},
                "append": {"type": "boolean"},
                "overwrite": {"type": "boolean"}
            },
            "required": ["path", "content"]
        }),
    );
    let edit_entry_props = json!({
        "path": {"type": "string", "description": "Project-relative path or a file address in a writable registered workspace (tofu://workspace/). Use one file per call for logical addresses."},
        "target": {"type": "string", "description": "Exact text to replace (optional when `symbol` is provided to replace the full AST symbol)."},
        "replacement": {"type": "string", "description": "Replacement text (empty string deletes the matched target or symbol)."},
        "replace_all": {"type": "boolean"},
        "start_line": {"type": "integer", "minimum": 1, "description": "Optional 1-based inclusive start line scoping target matching or disambiguating `symbol`."},
        "end_line": {"type": "integer", "minimum": 1, "description": "Optional 1-based inclusive end line scoping target matching or disambiguating `symbol`."},
        "symbol": {"type": "string", "description": "Optional fail-closed AST symbol target (e.g. `Struct::method` or `fn_name`); replaces the whole symbol when `target` is omitted or scopes `target` inside that symbol."}
    });
    map.insert(
        "edit_file".into(),
        json!({
            "type": "object",
            "properties": {
                "path": edit_entry_props["path"],
                "target": edit_entry_props["target"],
                "replacement": edit_entry_props["replacement"],
                "replace_all": {"type": "boolean"},
                "start_line": edit_entry_props["start_line"],
                "end_line": edit_entry_props["end_line"],
                "symbol": edit_entry_props["symbol"],
                "atomic": {"type": "boolean"},
                "edits": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": edit_entry_props
                    }
                }
            }
        }),
    );
    map.insert(
        "multi_edit".into(),
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string"},
                "atomic": {"type": "boolean"},
                "edits": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": edit_entry_props
                    }
                }
            },
            "required": ["edits"]
        }),
    );
    map.insert(
        "delete_file".into(),
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string"}
            },
            "required": ["path"]
        }),
    );
    map.insert(
        "move_file".into(),
        json!({
            "type": "object",
            "properties": {
                "source": {"type": "string"},
                "destination": {"type": "string"},
                "overwrite": {"type": "boolean"}
            },
            "required": ["source", "destination"]
        }),
    );
    map.insert(
        "apply_patch".into(),
        json!({
            "type": "object",
            "properties": {
                "patch": {
                    "type": "string",
                    "description": "Standard unified diff (`--- a/...` / `+++ b/...`) or Codex V4A patch (`*** Begin Patch` / `*** Update File:` / `*** Add File:` / `*** Delete File:` / `*** Move to:` / `@@ <header>` / `*** End Patch`)."
                }
            },
            "required": ["patch"]
        }),
    );
    map.insert(
        "run_command".into(),
        json!({
            "type": "object",
            "properties": {
                "command": {"type": "string", "description": "Shell command to execute (optional when sending input/stdin to or closing an active PTY session_id)."},
                "cwd": {"type": "string", "description": "Project-relative directory, or a tofu://workspace/ directory address. With workspace, this is an optional relative path in that workspace; use a binding alias when needed."},
                "workspace": {"type": "string", "description": "Registered workspace name or ID with approved execution on Home or a paired Linux node. Home resolves it before running, using its primary binding when cwd is omitted."},
                "workspace_candidates": tofu_resource_fabric::placement_advice::WorkspaceCandidates::schema(
                    "Select a workspace before dispatching the command. Omit workspace and cwd."
                ),
                "runtimes": {"type": "array", "items": {"type":"string"}, "description": "Toolchains required to start a registered workspace command, for example cargo. Omit to use the workspace's saved runtimes. An empty list overrides them for this command."},
                "services": {"type": "object", "description": "Map shell names to approved tofu://service addresses or public HTTP(S) URLs. Omit to use a registered workspace's saved bindings, or pass {} to override them with none. Use the variable in the command, for example curl --fail \"$DOWNLOAD_URL\". ToFu supplies a local GET URL for HTTP or local host:port for TCP.", "additionalProperties": {"type": "string"}},
                "timeout_seconds": {"type": "number"},
                "background": {"type":"boolean", "description":"Start a local command without waiting for exit. Requires a saved owner conversation and completion storage."},
                "pty": {"type": "boolean", "description": "Allocate a stateful interactive Unix PTY (enables isatty() CLIs, REPLs, gdb/pdb, and persistent shells/venvs)."},
                "session_id": {"type": "string", "description": "Named persistent PTY session ID to start or reuse across calls (preserves cwd, env, venv, and running REPL state)."},
                "input": {"type": "string", "description": "Raw input/keystrokes (e.g. \"\\n\", \"\\u0003\" for Ctrl-C) to write to an interactive PTY session (prefer `stdin` for active PTY write_input)."},
                "stdin": {"type": "string", "description": "Raw input/keystrokes (e.g. \"\\n\", \"\\u0003\" for Ctrl-C) to write directly to an active PTY session's standard input."},
                "close": {"type": "boolean", "description": "Close and reap the active PTY session identified by session_id."}
            }
        }),
    );
    let poll = super::command_background::poll_specification();
    map.insert("poll".into(), poll["function"]["parameters"].clone());
    map.insert(
        "check_background_command".into(),
        json!({
            "type": "object",
            "properties": {"command_id":{"type":"string"}, "wait_s":{"type":"number","minimum":0}},
            "required": ["command_id"],
        }),
    );
    let stop = super::command_background::kill_specification();
    for name in ["kill", "kill_background_command"] {
        map.insert(name.into(), stop["function"]["parameters"].clone());
    }
    map.insert("grep_search".into(), super::search::search_files_schema());
    map.insert("search_files".into(), super::search::search_files_schema());
    map.insert(
        "recall_span".into(),
        json!({
            "type": "object",
            "properties": {
                "seq_start": {"type": "integer", "minimum": 1},
                "seq_end": {"type": "integer", "minimum": 1},
                "child_frame_id": {"type": "integer", "minimum": 0},
                "byte_offset": {"type": "integer", "minimum": 0},
                "keyword_filter": {"type": "string"}
            },
            "required": ["seq_start"]
        }),
    );
    map.insert(
        "rule_board".into(),
        json!({
            "type": "object",
            "properties": {
                "op": {"type": "string", "enum": ["set", "remove"]},
                "key": {"type": "string"},
                "value": {"type": "string"}
            },
            "required": ["op", "key"]
        }),
    );
    map.insert(
        "project_memory".into(),
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["status", "list", "read", "record", "update", "supersede", "delete", "restore", "state", "rule", "sync"]
                },
                "id": {"type": "string"},
                "target": {"type": "string"},
                "kind": {"type": "string", "enum": ["decision", "lesson", "context", "digest"]},
                "title": {"type": "string"},
                "summary": {"type": "string"},
                "body": {"type": "string"},
                "tags": {"type": "array", "items": {"type": "string"}},
                "related_paths": {"type": "array", "items": {"type": "string"}},
                "supersedes_id": {"type": "string"},
                "expected_revision": {"type": "integer", "minimum": 1},
                "status": {"type": "string", "enum": ["active", "superseded", "disproved"]},
                "reason": {"type": "string"},
                "include_inactive": {"type": "boolean"},
                "pending_only": {"type": "boolean"},
                "trash": {"type": "boolean"},
                "objective": {"type": "string"},
                "active_focus": {"type": "array", "items": {"type": "string"}},
                "open_threads": {"type": "array", "items": {"type": "string"}},
                "blockers": {"type": "array", "items": {"type": "string"}},
                "recent_milestones": {"type": "array", "items": {"type": "string"}},
                "key": {"type": "string"},
                "value": {"type": "string"},
                "op": {"type": "string", "enum": ["set", "remove"]}
            },
            "required": ["action"]
        }),
    );
    map.insert("web_search".into(), super::web::search_parameters());
    map.insert("web_fetch".into(), super::web::fetch_parameters());
    map.insert("fetch_url".into(), super::web::fetch_parameters());
    map.insert(
        "ask_human".into(),
        json!({
            "type": "object",
            "properties": {
                "question": {"type": "string"},
                "response_type": {"type": "string"},
                "options": {"type": "array"}
            },
            "required": ["question"]
        }),
    );
    map.insert(
        "todo_write".into(),
        json!({
            "type": "object",
            "properties": {
                "items": {"type": "array"}
            },
            "required": ["items"]
        }),
    );
    for (name, spec) in super::surface::all_tool_specifications_ref() {
        map.entry(name.clone())
            .or_insert_with(|| spec["function"]["parameters"].clone());
    }
    for (alias, canonical) in [
        ("recall_memory", "search_memories"),
        ("save_memory", "create_memory"),
        ("search_files", "grep_search"),
        ("ask_user_question", "ask_human"),
        ("request_approval", "ask_human"),
        ("channels_list", "channel_threads"),
        ("channels_send", "channel_send"),
        ("router_inspect", "get_router_projects"),
        ("router_route", "route_to_project"),
    ] {
        if let Some(schema) = map.get(canonical).cloned() {
            map.entry(alias.to_owned()).or_insert(schema);
        }
    }
    for schema in map.values_mut() {
        let inlined = crate::schema::inline_schema_defs(schema);
        if &inlined != schema {
            *schema = inlined;
        }
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_routes_every_domain_and_separates_effect_classes() {
        assert_eq!(effect_class_for_tool("read_file"), EffectClass::ReadOnly);
        for tool in ["poll", "check_background_command"] {
            assert_eq!(effect_class_for_tool(tool), EffectClass::ReadOnly);
            assert_eq!(route_for_tool(tool), Some(ToolRoute::Native));
        }
        assert_eq!(effect_class_for_tool("pdf_extract"), EffectClass::ReadOnly);
        assert_eq!(effect_class_for_tool("pptx_read"), EffectClass::ReadOnly);
        for storage_tool in [
            "resource_storage",
            "delegate_project_work",
            "get_project_workers",
            "router_project",
            "route_to_project",
            "get_router_projects",
            "get_coordinator_task_boards",
            "channels_list",
            "channel_send",
            "router_inspect",
            "router_route",
            "watchdog_snapshot",
            "resume_stalled_continuation",
        ] {
            assert_eq!(
                route_for_tool(storage_tool),
                Some(ToolRoute::Storage),
                "expected Storage route for {storage_tool}"
            );
        }
        assert_eq!(effect_class_for_tool("pptx_create"), EffectClass::Mutating);
        assert_eq!(effect_class_for_tool("docx_create"), EffectClass::Mutating);
        assert_eq!(effect_class_for_tool("plugin_list"), EffectClass::ReadOnly);
        assert_eq!(effect_class_for_tool("plugin_call"), EffectClass::Mutating);
        assert_eq!(
            effect_class_for_tool("trading_order"),
            EffectClass::Mutating
        );
        assert_eq!(effect_class_for_tool("git_status"), EffectClass::ReadOnly);
        assert_eq!(effect_class_for_tool("apply_patch"), EffectClass::Mutating);
        assert_eq!(effect_class_for_tool("unknown_tool"), EffectClass::Mutating);

        assert_eq!(route_for_tool("browser_navigate"), Some(ToolRoute::Browser));
        assert!(matches!(
            route_for_tool("pdf_to_markdown"),
            Some(ToolRoute::Retired { .. })
        ));
        assert!(matches!(
            route_for_tool("plugin__trading_quote"),
            Some(ToolRoute::Retired { .. })
        ));
        assert_eq!(
            route_for_tool("slides_create"),
            Some(ToolRoute::DomainCli {
                domain: DomainKind::MediaStudio,
                op: "slides_render"
            })
        );
        assert_eq!(
            route_for_tool("paper_search"),
            Some(ToolRoute::DomainCli {
                domain: DomainKind::Paper,
                op: "paper_search"
            })
        );
        assert_eq!(route_for_tool("knowledge_search"), Some(ToolRoute::Storage));
        assert_eq!(route_for_tool("search_knowledge"), Some(ToolRoute::Storage));
        assert_eq!(route_for_tool("knowledge_get"), Some(ToolRoute::Storage));
        assert_eq!(route_for_tool("knowledge_list"), Some(ToolRoute::Storage));
        assert_eq!(
            route_for_tool("knowledge_upsert"),
            Some(ToolRoute::DomainCli {
                domain: DomainKind::KnowledgeStudio,
                op: "knowledge_upsert"
            })
        );
        assert_eq!(
            route_for_tool("knowledge_write"),
            Some(ToolRoute::DomainCli {
                domain: DomainKind::KnowledgeStudio,
                op: "knowledge_upsert"
            })
        );
        assert_eq!(
            route_for_tool("orchestration_status"),
            Some(ToolRoute::Storage)
        );
        assert_eq!(
            route_for_tool("orchestration_run"),
            Some(ToolRoute::Storage)
        );
        assert_eq!(
            route_for_tool("produce_report"),
            Some(ToolRoute::DomainCli {
                domain: DomainKind::Research,
                op: "produce_report"
            })
        );
        assert_eq!(route_for_tool("admit_dag"), Some(ToolRoute::Storage));
        assert_eq!(route_for_tool("verify_dag_node"), Some(ToolRoute::Storage));
        assert_eq!(route_for_tool("topology_board"), Some(ToolRoute::Storage));
        assert_eq!(
            route_for_tool("emit_scoped_directive"),
            Some(ToolRoute::Storage)
        );
        assert_eq!(
            route_for_tool("evaluate_decision_proposal"),
            Some(ToolRoute::Storage)
        );
        assert_eq!(route_for_tool("project_list"), None);
        assert_eq!(route_for_tool("worktree_list"), None);
        assert_eq!(route_for_tool("worktree_create"), None);
        assert_eq!(route_for_tool("worktree_remove"), None);
        assert_eq!(route_for_tool("desktop_action"), None);
        assert_eq!(route_for_tool("swarm_dispatch"), None);
    }

    #[test]
    fn run_command_schema_exposes_stateful_pty_fields_and_edit_patch_v2_fields() {
        let schemas = builtin_tool_schemas();

        // 1. `run_command` exposes full stateful Unix PTY fields (`pty`, `session_id`, `input`, `stdin`, `close`)
        //    with concise descriptions and permits PTY follow-up calls without `command`.
        let run_cmd = schemas
            .get("run_command")
            .expect("run_command schema present");
        let run_props = run_cmd["properties"]
            .as_object()
            .expect("run_command properties");
        for (field, expected_ty) in [
            ("command", "string"),
            ("pty", "boolean"),
            ("session_id", "string"),
            ("input", "string"),
            ("stdin", "string"),
            ("close", "boolean"),
        ] {
            let prop = run_props
                .get(field)
                .unwrap_or_else(|| panic!("run_command missing property {field}"));
            assert_eq!(prop["type"], expected_ty, "run_command.{field} type");
            assert!(
                prop["description"]
                    .as_str()
                    .is_some_and(|d| !d.trim().is_empty()),
                "run_command.{field} must carry a non-empty description: {prop}"
            );
        }
        // PTY follow-up calls (close / stdin / input) without `command` MUST pass schema validation!
        for raw in [
            r#"{"session_id": "pyrepl", "close": true}"#,
            r#"{"session_id": "pyrepl", "stdin": "print(1)\n"}"#,
            r#"{"session_id": "pyrepl", "input": "\u0003"}"#,
            r#"{"pty": true, "command": "python3 -i"}"#,
        ] {
            let parsed = crate::engine::tool_repair::parse_and_repair_tool_arguments(
                "run_command",
                raw,
                Some(run_cmd),
            )
            .unwrap_or_else(|e| panic!("PTY run_command args {raw} rejected by schema: {e:?}"));
            assert!(parsed.args.is_object());
        }

        // 2. `edit_file` exposes `start_line`, `end_line`, and `symbol` (top-level & inside `edits[]`).
        let edit_schema = schemas.get("edit_file").expect("edit_file schema present");
        let edit_props = edit_schema["properties"]
            .as_object()
            .expect("edit_file properties");
        for (field, expected_ty) in [
            ("start_line", "integer"),
            ("end_line", "integer"),
            ("symbol", "string"),
        ] {
            let prop = edit_props
                .get(field)
                .unwrap_or_else(|| panic!("edit_file missing property {field}"));
            assert_eq!(prop["type"], expected_ty, "edit_file.{field} type");
            assert!(
                prop["description"]
                    .as_str()
                    .is_some_and(|d| !d.trim().is_empty()),
                "edit_file.{field} must carry a non-empty description"
            );
            assert_eq!(
                edit_props["edits"]["items"]["properties"][field]["type"], expected_ty,
                "edit_file.edits[].{field} type"
            );
        }
        // Coercing stringified line numbers and accepting symbol-only edits without `target` works cleanly.
        let repaired_edit = crate::engine::tool_repair::parse_and_repair_tool_arguments(
            "edit_file",
            r#"{"path":"src/lib.rs","symbol":"Engine::run","start_line":"10","end_line":"25","replacement":"fn run() {}"}"#,
            Some(edit_schema),
        )
        .expect("symbol-only edit_file with coerced line bounds must pass schema");
        assert_eq!(repaired_edit.args["start_line"], 10);
        assert_eq!(repaired_edit.args["end_line"], 25);

        // 3. `apply_patch` documents both unified diff and Codex V4A patch grammar.
        let patch_schema = schemas
            .get("apply_patch")
            .expect("apply_patch schema present");
        let patch_desc = patch_schema["properties"]["patch"]["description"]
            .as_str()
            .unwrap_or("");
        assert!(
            patch_desc.contains("unified diff") && patch_desc.contains("*** Begin Patch"),
            "apply_patch description must document dual formats: {patch_desc}"
        );
    }

    #[test]
    fn glob_and_find_files_validation_schemas_match_advertised_batch_surface() {
        let schemas = builtin_tool_schemas();
        let advertised = super::super::surface::all_tool_specifications_ref();

        for name in ["glob", "find_files", "grep_search", "search_files"] {
            let validation = schemas
                .get(name)
                .unwrap_or_else(|| panic!("missing validation schema for {name}"));
            let wire = &advertised
                .get(name)
                .unwrap_or_else(|| panic!("missing advertised spec for {name}"))["function"]
                ["parameters"];
            assert_eq!(
                validation, wire,
                "validation schema drifted from advertised wire schema for {name}"
            );
        }

        // Exact shape Neon produced when following the advertised `glob` schema:
        // batch `searches[]` without top-level `pattern` must pass validation.
        let neon_batch = json!({
            "searches": [
                {"pattern": "**/*", "path": "frontend/src/conversation"},
                {"path": "frontend/src/styles", "pattern": "*tool*"},
                {"path": "docs", "pattern": "*FRONTEND*"}
            ]
        })
        .to_string();
        let parsed = crate::engine::tool_repair::parse_and_repair_tool_arguments(
            "glob",
            &neon_batch,
            schemas.get("glob"),
        )
        .expect("glob searches[] batch must pass schema validation");
        assert_eq!(parsed.args["searches"].as_array().map(Vec::len), Some(3));
    }

    #[test]
    fn advertised_tool_schemas_do_not_require_fields_missing_from_wire_schema() {
        let schemas = builtin_tool_schemas();
        let advertised = super::super::surface::all_tool_specifications_ref();
        let mut drift = Vec::new();
        for (name, spec) in advertised {
            let Some(validation) = schemas.get(name) else {
                continue;
            };
            let wire = &spec["function"]["parameters"];
            let wire_props = wire["properties"].as_object();
            let val_props = validation["properties"].as_object();
            if let (Some(wp), Some(vp)) = (wire_props, val_props) {
                for key in wp.keys() {
                    if !vp.contains_key(key) {
                        drift.push(format!(
                            "{name}: advertised property `{key}` absent from validation schema"
                        ));
                    }
                }
            }
            let wire_req: std::collections::BTreeSet<&str> = wire["required"]
                .as_array()
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let val_req: std::collections::BTreeSet<&str> = validation["required"]
                .as_array()
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            for req in val_req.difference(&wire_req) {
                drift.push(format!(
                    "{name}: validation requires `{req}` not required by advertised schema"
                ));
            }
        }
        assert!(
            drift.is_empty(),
            "validation vs advertised schema drift detected:\n{}",
            drift.join("\n")
        );
    }
}
