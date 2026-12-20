//! Project workspace, Git landing/lanes, consultation, and file routes.

use super::{v4, Access::Require, Owner, RouteRegistration};

const PROJECTS: Owner = owner!("routes/projects");
const PROJECTS_BRAIN: Owner = owner!("routes/projects/brain");
const PROJECTS_DISPATCH_DAG: Owner = owner!("routes/projects/dispatch_dag");
const PROJECTS_PROGRESS_PRUNE: Owner = owner!("routes/projects/progress_prune");
const PROJECTS_PROGRESS_REVIVE: Owner = owner!("routes/projects/progress_revive");
const PROJECTS_COORDINATION_SUMMARY: Owner = owner!("routes/projects/coordination_summary");
const PROJECT_WORKSPACE_INTEGRATION: Owner = owner!(
    "routes/project_workspace/integration",
    "routes/project_workspace"
);
const PROJECTS_MEMORY: Owner = owner!("routes/projects/memory");
const PROJECT_WORKSPACE: Owner = owner!("routes/project_workspace");

pub(super) const ROUTES: &[RouteRegistration] = &[
    v4("DELETE", "/api/v4/project", Require(&["chat"]))
        .operation("api_v1_project_v4_project_clear_4_delete")
        .describe(&["project"], "Clear the active project")
        .handler(PROJECTS, "project_clear"),
    v4("GET", "/api/v4/project/board", Require(&["conversations"]))
        .operation("api_v1_project_brain_v4_project_brain_board_17_get")
        .describe(&["project"], "Read automatic project work items")
        .handler(PROJECTS_BRAIN, "project_brain_board"),
    v4("GET", "/api/v4/project/brain/checkers", Require(&["conversations"]))
        .operation("api_v1_project_brain_v4_project_brain_checkers_27_get")
        .describe(&["project"], "List versioned project checker definitions")
        .handler(PROJECTS_BRAIN, "project_brain_checkers"),
    v4("POST", "/api/v4/project/brain/checkers/register", Require(&["chat"]))
        .operation("api_v1_project_brain_v4_project_brain_checker_register_28_post")
        .describe(&["project"], "Register an immutable checker version")
        .handler(PROJECTS_BRAIN, "project_brain_checker_register"),
    v4("POST", "/api/v4/project/brain/checkers/run", Require(&["chat"]))
        .operation("api_v1_project_brain_v4_project_brain_checker_run_29_post")
        .describe(&["project"], "Run one registered checker version")
        .handler(PROJECTS_BRAIN, "project_brain_checker_run"),
    v4("GET", "/api/v4/project/brain/status", Require(&["conversations"]))
        .operation("api_v1_project_brain_v4_project_brain_status_21_get")
        .describe(&["project"], "Read derived Project Brain status")
        .handler(PROJECTS_BRAIN, "project_brain_status"),
    v4("GET", "/api/v4/project/brain/summary", Require(&["conversations"]))
        .operation("api_v1_project_brain_v4_project_brain_summary_22_get")
        .describe(&["project"], "Read compact Project Brain projection summary")
        .handler(PROJECTS_BRAIN, "project_brain_summary"),
    v4("GET", "/api/v4/project/brain/watch", Require(&["conversations"]))
        .operation("api_v1_project_brain_v4_project_brain_watch_23_get")
        .describe(&["project"], "Read project Watch items")
        .handler(PROJECTS_BRAIN, "project_brain_watch"),
    v4("POST", "/api/v4/project/brain/watch/add", Require(&["conversations"]))
        .operation("api_v1_project_brain_v4_project_brain_watch_add_24_post")
        .describe(&["project"], "Add a human-maintained Watch item")
        .handler(PROJECTS_BRAIN, "project_brain_watch_add"),
    v4("POST", "/api/v4/project/brain/watch/delete", Require(&["conversations"]))
        .operation("api_v1_project_brain_v4_project_brain_watch_delete_26_post")
        .describe(&["project"], "Delete a human-maintained Watch item")
        .handler(PROJECTS_BRAIN, "project_brain_watch_delete"),
    v4("POST", "/api/v4/project/brain/watch/update", Require(&["conversations"]))
        .operation("api_v1_project_brain_v4_project_brain_watch_update_25_post")
        .describe(&["project"], "Update a human-maintained Watch item")
        .handler(PROJECTS_BRAIN, "project_brain_watch_update"),
    v4("POST", "/api/v4/project/browse", Require(&["chat"]))
        .operation("api_v1_project_v4_project_browse_5_post")
        .describe(&["project"], "List a directory")
        .handler(PROJECTS, "project_browse"),
    v4("GET", "/api/v4/project/charter", Require(&["conversations"]))
        .operation("api_v1_project_brain_v4_project_brain_charter_20_get")
        .describe(&["project"], "Read executable checker-backed Charter")
        .handler(PROJECTS_BRAIN, "project_brain_charter"),
    v4("POST", "/api/v4/project/charter/decision/promote", Require(&["conversations"]))
        .operation("api_v1_project_brain_v4_project_brain_decision_promote_30_post")
        .describe(&["project"], "Promote an assistant conclusion with a checker")
        .handler(PROJECTS_BRAIN, "project_brain_decision_promote"),
    v4("GET", "/api/v4/project/coordination", Require(&["conversations"]))
        .operation("api_v1_project_brain_v4_project_coordination_read_0_get")
        .describe(&["project"], "Read explicit project coordinator binding")
        .handler(PROJECTS_BRAIN, "project_coordination_read"),
    v4("GET", "/api/v4/project/coordination/assignments", Require(&["chat"]))
        .operation("api_v1_project_brain_v4_project_assignment_list_13_get")
        .describe(&["project"], "Read bounded assignment facts or reconcile an exact command without execution")
        .handler(PROJECTS_BRAIN, "project_assignment_list"),
    v4("POST", "/api/v4/project/coordination/assignments", Require(&["chat"]))
        .operation("api_v1_project_brain_v4_project_assignment_create_12_post")
        .describe(&["project"], "Explicitly authorize and dispatch a bounded no-tool consultation")
        .handler(PROJECTS_BRAIN, "project_assignment_create"),
    v4("POST", "/api/v4/project/coordination/assignments/dispatch", Require(&["chat"]))
        .operation("api_v1_project_brain_v4_project_assignment_dispatch_14_post")
        .describe(&["project"], "Retry the same authorized consultation command without new grant")
        .handler(PROJECTS_BRAIN, "project_assignment_dispatch"),
    v4("POST", "/api/v4/project/coordination/assignments/publish", Require(&["chat"]))
        .operation("api_v1_project_brain_v4_project_assignment_publish_18_post")
        .describe(&["project"], "Explicitly authorize publication of an accepted exact file-task result")
        .handler(PROJECTS_BRAIN, "project_assignment_publish"),
    v4("POST", "/api/v4/project/coordination/assignments/review", Require(&["chat"]))
        .operation("api_v1_project_brain_v4_project_assignment_review_16_post")
        .describe(&["project"], "Record review of an exact completed consultation result; not delivery")
        .handler(PROJECTS_BRAIN, "project_assignment_review"),
    v4("POST", "/api/v4/project/coordination/assignments/revoke", Require(&["chat"]))
        .operation("api_v1_project_brain_v4_project_assignment_revoke_15_post")
        .describe(&["project"], "Revoke project grant then cancel its exact existing attempt")
        .handler(PROJECTS_BRAIN, "project_assignment_revoke"),
    v4("GET", "/api/v4/project/coordination/batches", Require(&["chat"]))
        .operation("api_v1_project_brain_v4_project_batch_receipt_45_get")
        .describe(&["project"], "Read an exact batch command receipt without authorizing or dispatching")
        .handler(PROJECTS_DISPATCH_DAG, "project_batch_receipt"),
    v4("POST", "/api/v4/project/coordination/batches", Require(&["chat"]))
        .operation("api_v1_project_brain_v4_project_batch_create_44_post")
        .describe(&["project"], "Authorize one bounded parallel conversation batch before independent dispatch")
        .handler(PROJECTS_DISPATCH_DAG, "project_batch_create"),
    v4("POST", "/api/v4/project/coordination/batches/dispatch", Require(&["chat"]))
        .operation("api_v1_project_brain_v4_project_batch_dispatch_46_post")
        .describe(&["project"], "Retry only the original approved batch through existing conversation commands")
        .handler(PROJECTS_DISPATCH_DAG, "project_batch_dispatch"),
    v4("POST", "/api/v4/project/coordination/bind", Require(&["conversations"]))
        .operation("api_v1_project_brain_v4_project_coordination_bind_9_post")
        .describe(&["project"], "Clear or reaffirm the current project coordinator binding")
        .handler(PROJECTS_BRAIN, "project_coordination_bind"),
    v4("GET", "/api/v4/project/coordination/budget", Require(&["conversations"]))
        .operation("api_v1_project_brain_v4_project_coordinator_budget_read_3_get")
        .describe(&["project"], "Read combined Coordinator and Worker usage for the current request (no spending limit)")
        .handler(PROJECTS_BRAIN, "project_coordinator_budget_read"),
    v4("GET", "/api/v4/project/coordination/conversations", Require(&["conversations"]))
        .operation("api_v1_project_brain_v4_project_coordination_conversations_1_get")
        .describe(&["project"], "Read a bounded project conversation page, including unstarted workers")
        .handler(PROJECTS_BRAIN, "project_coordination_conversations"),
    v4("POST", "/api/v4/project/coordination/create", Require(&["conversations"]))
        .operation("api_v1_project_brain_v4_project_coordination_create_10_post")
        .describe(&["project"], "Create an independent project coordinator conversation without execution")
        .handler(PROJECTS_BRAIN, "project_coordination_create"),
    v4("GET", "/api/v4/project/coordination/deliverables", Require(&["conversations"]))
        .operation("api_v1_project_brain_v4_project_lead_deliverables_read_6_get")
        .describe(&["project"], "Read one page of a lead conversation's deliverables, newest first")
        .handler(PROJECTS_BRAIN, "project_lead_deliverables_read"),
    v4("GET", "/api/v4/project/coordination/lifecycle", Require(&["chat"]))
        .operation("getProjectFollowUp")
        .describe(&["project"], "Read project follow-up")
        .handler(PROJECTS, "getProjectFollowUp"),
    v4("POST", "/api/v4/project/coordination/lifecycle", Require(&["chat"]))
        .operation("changeProjectFollowUp")
        .describe(&["project"], "Change project follow-up")
        .handler(PROJECTS, "changeProjectFollowUp"),
    v4("GET", "/api/v4/project/coordination/messages", Require(&["conversations"]))
        .operation("api_v1_project_brain_v4_project_message_receipts_11_get")
        .describe(&["project"], "Read scoped project conversation message receipts")
        .handler(PROJECTS_BRAIN, "project_message_receipts"),
    v4("GET", "/api/v4/project/coordination/progress", Require(&["conversations"]))
        .operation("api_v1_project_brain_v4_project_coordinator_progress_read_4_get")
        .describe(&["project"], "Read the Coordinator's task board for the current binding")
        .handler(PROJECTS_BRAIN, "project_coordinator_progress_read"),
    v4("GET", "/api/v4/project/coordination/progress/history", Require(&["conversations"]))
        .operation("api_v1_project_brain_v4_project_coordinator_progress_history_read_5_get")
        .describe(&["project"], "Read every task the Coordinator's task board ever showed, one page at a time")
        .handler(PROJECTS_BRAIN, "project_coordinator_progress_history_read"),
    v4("POST", "/api/v4/project/coordination/progress/prune", Require(&["conversations"]))
        .operation("api_v1_project_brain_v4_project_coordinator_progress_prune_post")
        .describe(&["project"], "Archive accountable finished or cancelled tasks off the Coordinator task board and rewrite open limits/orphaned dispatches in place to cancelled with a reason")
        .handler(PROJECTS_PROGRESS_PRUNE, "project_coordinator_progress_prune"),
    v4("POST", "/api/v4/project/coordination/progress/revive", Require(&["conversations"]))
        .operation("api_v1_project_brain_v4_project_coordinator_progress_revive_post")
        .describe(&["project"], "Audited owner-scoped wake of an idle Coordinator to probe and revive ready, dangling-decision, orphaned, or recheckable external-wait tasks")
        .handler(PROJECTS_PROGRESS_REVIVE, "project_coordinator_progress_revive"),
    v4("POST", "/api/v4/project/coordination/report-links", Require(&["conversations"]))
        .operation("api_v1_project_brain_v4_project_coordinator_report_links_write_7_post")
        .describe(&["project"], "Link a lead's earlier reports to its board tasks by title")
        .handler(PROJECTS_BRAIN, "project_coordinator_report_links_write"),
    v4("GET", "/api/v4/project/coordination/reports", Require(&["conversations"]))
        .operation("api_v1_project_brain_v4_project_coordinator_report_read_2_get")
        .describe(&["project"], "Read the latest Coordinator report and durable unread state")
        .handler(PROJECTS_BRAIN, "project_coordinator_report_read"),
    v4("POST", "/api/v4/project/coordination/reports/read", Require(&["conversations"]))
        .operation("api_v1_project_brain_v4_project_coordinator_report_ack_8_post")
        .describe(&["project"], "Acknowledge the exact displayed Coordinator report")
        .handler(PROJECTS_BRAIN, "project_coordinator_report_ack"),
    v4("GET", "/api/v4/project/coordination/responsibilities", Require(&["chat"]))
        .operation("api_v1_project_brain_v4_project_responsibility_list_35_get")
        .describe(&["project"], "Read bounded responsibility facts without triggering an occurrence")
        .handler(PROJECTS_BRAIN, "project_responsibility_list"),
    v4("POST", "/api/v4/project/coordination/responsibilities", Require(&["chat"]))
        .operation("api_v1_project_brain_v4_project_responsibility_create_34_post")
        .describe(&["project"], "Create a finite human-authorized responsibility through existing automation")
        .handler(PROJECTS_BRAIN, "project_responsibility_create"),
    v4("POST", "/api/v4/project/coordination/responsibilities/cancel", Require(&["chat"]))
        .operation("api_v1_project_brain_v4_project_responsibility_cancel_38_post")
        .describe(&["project"], "Cancel a revision-pinned responsibility and revoke its exact active children")
        .handler(PROJECTS_BRAIN, "project_responsibility_cancel"),
    v4("POST", "/api/v4/project/coordination/responsibilities/pause", Require(&["chat"]))
        .operation("api_v1_project_brain_v4_project_responsibility_pause_37_post")
        .describe(&["project"], "Pause future responsibility occurrences at the current revision")
        .handler(PROJECTS_BRAIN, "project_responsibility_pause"),
    v4("GET", "/api/v4/project/coordination/responsibilities/read", Require(&["chat"]))
        .operation("api_v1_project_brain_v4_project_responsibility_read_36_get")
        .describe(&["project"], "Read an exact responsibility without renewing authority")
        .handler(PROJECTS_BRAIN, "project_responsibility_read"),
    v4("POST", "/api/v4/project/coordination/responsibilities/reconcile", Require(&["chat"]))
        .operation("api_v1_project_brain_v4_project_responsibility_reconcile_39_post")
        .describe(&["project"], "Reconcile exact existing responsibility commands without renewed allowance")
        .handler(PROJECTS_BRAIN, "project_responsibility_reconcile"),
    v4("GET", "/api/v4/project/coordination/scope-changes", Require(&["chat"]))
        .operation("api_v1_project_brain_v4_project_scope_change_list_32_get")
        .describe(&["project"], "Read scope withdrawal receipts or reconcile an exact command without effects")
        .handler(PROJECTS_BRAIN, "project_scope_change_list"),
    v4("POST", "/api/v4/project/coordination/scope-changes", Require(&["chat"]))
        .operation("api_v1_project_brain_v4_project_scope_change_create_31_post")
        .describe(&["project"], "Apply explicit human scope withdrawal with exact grant revision pins")
        .handler(PROJECTS_BRAIN, "project_scope_change_create"),
    v4("POST", "/api/v4/project/coordination/scope-changes/retry", Require(&["chat"]))
        .operation("api_v1_project_brain_v4_project_scope_change_retry_33_post")
        .describe(&["project"], "Retry cancellation and passive notification of the same revoked scope change")
        .handler(PROJECTS_BRAIN, "project_scope_change_retry"),
    v4("GET", "/api/v4/project/coordination/shared-files", Require(&["chat"]))
        .operation("api_v1_project_brain_v4_project_shared_files_list_40_get")
        .describe(&["project"], "Read a bounded page of explicitly declared shared file versions")
        .handler(PROJECTS_BRAIN, "project_shared_files_list"),
    v4("POST", "/api/v4/project/coordination/shared-files/read", Require(&["chat"]))
        .operation("api_v1_project_brain_v4_project_shared_file_read_42_post")
        .describe(&["project"], "Read an exact pinned shared file version as untrusted DATA only")
        .handler(PROJECTS_BRAIN, "project_shared_file_read"),
    v4("POST", "/api/v4/project/coordination/shared-files/refresh", Require(&["chat"]))
        .operation("api_v1_project_brain_v4_project_shared_file_refresh_43_post")
        .describe(&["project"], "Refresh exact-version observations or record a human-authorized replacement path")
        .handler(PROJECTS_BRAIN, "project_shared_file_refresh"),
    v4("POST", "/api/v4/project/coordination/shared-files/register", Require(&["chat"]))
        .operation("api_v1_project_brain_v4_project_shared_file_register_41_post")
        .describe(&["project"], "Register an explicit shared file with its source and current index revision")
        .handler(PROJECTS_BRAIN, "project_shared_file_register"),
    v4("GET", "/api/v4/project/coordination/summary", Require(&["conversations"]))
        .operation("api_v1_project_brain_v4_project_coordination_summary_get")
        .describe(&["project"], "Read batched owner-scoped coordination overview across Router, Watchdog, and all projects")
        .handler(PROJECTS_COORDINATION_SUMMARY, "project_coordination_summary"),
    v4("GET", "/api/v4/project/feed", Require(&["conversations"]))
        .operation("api_v1_project_brain_v4_project_brain_feed_19_get")
        .describe(&["project"], "Read important project narrative events")
        .handler(PROJECTS_BRAIN, "project_brain_feed"),
    v4("POST", "/api/v4/project/git-root-hint", Require(&["conversations"]))
        .operation("api_v1_project_v4_project_git_root_hint_2_post")
        .describe(&["project"], "Nearest enclosing git root for a directory")
        .handler(PROJECTS, "project_git_root_hint"),
    v4("POST", "/api/v4/project/gitignore/accept", Require(&["chat"]))
        .operation("api_v1_project_v4_project_gitignore_accept_16_post")
        .describe(&["project"], "Append directories to the project .gitignore")
        .handler(PROJECTS, "project_gitignore_accept"),
    v4("POST", "/api/v4/project/gitignore/dismiss", Require(&["chat"]))
        .operation("api_v1_project_v4_project_gitignore_dismiss_17_post")
        .describe(&["project"], "Drop dirs from the suggestion registry")
        .handler(PROJECTS, "project_gitignore_dismiss"),
    v4("GET", "/api/v4/project/gitignore/suggestions", Require(&["conversations"]))
        .operation("api_v1_project_v4_project_gitignore_suggestions_15_get")
        .describe(&["project"], "List pending .gitignore suggestions")
        .handler(PROJECTS, "project_gitignore_suggestions"),
    v4("POST", "/api/v4/project/integration/checkpoint", Require(&["chat"]))
        .operation("api_v1_integration_v4_integration_checkpoint_route_3_post")
        .describe(&["project"], "Capture a writer checkpoint without staging its index")
        .handler(PROJECT_WORKSPACE_INTEGRATION, "integration_checkpoint_route"),
    v4("POST", "/api/v4/project/integration/create", Require(&["chat"]))
        .operation("api_v1_integration_v4_integration_create_route_1_post")
        .describe(&["project"], "Create a managed writer worktree")
        .handler(PROJECT_WORKSPACE_INTEGRATION, "integration_create_route"),
    v4("POST", "/api/v4/project/integration/discard", Require(&["chat"]))
        .operation("api_v1_integration_v4_integration_discard_route_6_post")
        .describe(&["project"], "Discard an integration workspace without deleting its refs")
        .handler(PROJECT_WORKSPACE_INTEGRATION, "integration_discard_route"),
    v4("POST", "/api/v4/project/integration/promote", Require(&["chat"]))
        .operation("api_v1_integration_v4_integration_promote_route_7_post")
        .describe(&["project"], "Promote candidate to the known-good stable ref")
        .handler(PROJECT_WORKSPACE_INTEGRATION, "integration_promote_route"),
    v4("POST", "/api/v4/project/integration/prune", Require(&["chat"]))
        .operation("api_v1_integration_v4_integration_prune_route_9_post")
        .describe(&["project"], "Prune stale Git worktree metadata")
        .handler(PROJECT_WORKSPACE_INTEGRATION, "integration_prune_route"),
    v4("POST", "/api/v4/project/integration/reconcile-head", Require(&["chat"]))
        .operation("api_v1_integration_v4_integration_reconcile_head_route_8_post")
        .describe(&["project"], "Reconcile committed canonical HEAD into candidate")
        .handler(PROJECT_WORKSPACE_INTEGRATION, "integration_reconcile_head_route"),
    v4("POST", "/api/v4/project/integration/register", Require(&["chat"]))
        .operation("api_v1_integration_v4_integration_register_route_2_post")
        .describe(&["project"], "Register an existing writer worktree")
        .handler(PROJECT_WORKSPACE_INTEGRATION, "integration_register_route"),
    v4("POST", "/api/v4/project/integration/retry", Require(&["chat"]))
        .operation("api_v1_integration_v4_integration_retry_route_5_post")
        .describe(&["project"], "Retry an existing quarantined checkpoint")
        .handler(PROJECT_WORKSPACE_INTEGRATION, "integration_retry_route"),
    v4("GET", "/api/v4/project/integration/status", Require(&["conversations"]))
        .operation("api_v1_integration_v4_integration_status_route_0_get")
        .describe(&["project"], "Deterministic integration pipeline status")
        .handler(PROJECT_WORKSPACE_INTEGRATION, "integration_status_route"),
    v4("POST", "/api/v4/project/integration/submit", Require(&["chat"]))
        .operation("api_v1_integration_v4_integration_submit_route_4_post")
        .describe(&["project"], "Checkpoint and enqueue a writer workspace")
        .handler(PROJECT_WORKSPACE_INTEGRATION, "integration_submit_route"),
    v4("GET", "/api/v4/project/memory", Require(&["agents:memory"]))
        .operation("api_v4_project_memory_get")
        .describe(&["project"], "Read portable repo-native project memory snapshot (.tofu/memory/)")
        .handler(PROJECTS_MEMORY, "handle_project_memory_get"),
    v4("POST", "/api/v4/project/memory", Require(&["agents:memory"]))
        .operation("api_v4_project_memory_post")
        .describe(&["project"], "Mutate portable repo-native project memory (create, update, supersede, confirm, delete, restore, purge, state, rule, git_mode, init_agents_link)")
        .handler(PROJECTS_MEMORY, "handle_project_memory_mutate"),
    v4("GET", "/api/v4/project/memory/export", Require(&["agents:memory"]))
        .operation("api_v4_project_memory_export_get")
        .describe(&["project"], "Export portable project memory archive bundle")
        .handler(PROJECTS_MEMORY, "handle_project_memory_export"),
    v4("POST", "/api/v4/project/memory/import", Require(&["agents:memory"]))
        .operation("api_v4_project_memory_import_post")
        .describe(&["project"], "Import portable project memory archive bundle")
        .handler(PROJECTS_MEMORY, "handle_project_memory_import"),
    v4("POST", "/api/v4/project/memory/sync", Require(&["agents:memory"]))
        .operation("api_v4_project_memory_sync_post")
        .describe(&["project"], "Sync online Coordinator ledger compaction archives and rules into .tofu/memory/")
        .handler(PROJECTS_MEMORY, "handle_project_memory_sync"),
    v4("POST", "/api/v4/project/mkdir", Require(&["chat"]))
        .operation("api_v1_project_v4_project_mkdir_6_post")
        .describe(&["project"], "Create a new folder")
        .handler(PROJECTS, "project_mkdir"),
    v4("PUT", "/api/v4/project/paths", Require(&["chat"]))
        .operation("api_v1_project_v4_project_paths_1_put")
        .describe(&["project"], "Atomically set primary + extra project paths")
        .handler(PROJECTS, "project_paths"),
    v4("DELETE", "/api/v4/project/recent", Require(&["conversations"]))
        .operation("api_v1_project_v4_project_recent_8_delete")
        .describe(&["project"], "Recent project paths CRUD")
        .handler(PROJECTS, "project_recent"),
    v4("GET", "/api/v4/project/recent", Require(&["conversations"]))
        .operation("api_v1_project_v4_project_recent_8_get")
        .describe(&["project"], "Recent project paths CRUD")
        .handler(PROJECTS, "project_recent"),
    v4("POST", "/api/v4/project/recent", Require(&["conversations"]))
        .operation("api_v1_project_v4_project_recent_8_post")
        .describe(&["project"], "Recent project paths CRUD")
        .handler(PROJECTS, "project_recent"),
    v4("POST", "/api/v4/project/recent/relink", Require(&["conversations"]))
        .operation("api_v1_project_v4_project_recent_relink_9_post")
        .describe(&["project"], "Re-key a renamed/moved project to its new path")
        .handler(PROJECTS, "project_recent_relink"),
    v4("POST", "/api/v4/project/redo", Require(&["chat"]))
        .operation("api_v1_project_v4_project_redo_13_post")
        .describe(&["project"], "Re-apply a previously-undone round")
        .handler(PROJECT_WORKSPACE, "handle"),
    v4("POST", "/api/v4/project/rescan", Require(&["chat"]))
        .operation("api_v1_project_v4_project_rescan_14_post")
        .describe(&["project"], "Re-scan the active project (refresh file index + stats)")
        .handler(PROJECTS, "project_rescan"),
    v4("POST", "/api/v4/project/rmdir", Require(&["chat"]))
        .operation("api_v1_project_v4_project_rmdir_7_post")
        .describe(&["project"], "Delete a folder (moved to a recoverable trash bin)")
        .handler(PROJECTS, "project_rmdir"),
    v4("POST", "/api/v4/project/set", Require(&["chat"]))
        .operation("api_v1_project_v4_project_set_0_post")
        .describe(&["project"], "Set the primary project root")
        .handler(PROJECTS, "project_set"),
    v4("GET", "/api/v4/project/status", Require(&["conversations"]))
        .operation("api_v1_project_v4_project_status_3_get")
        .describe(&["project"], "Active project state")
        .handler(PROJECTS, "project_status"),
    v4("POST", "/api/v4/project/undo", Require(&["chat"]))
        .operation("api_v1_project_v4_project_undo_11_post")
        .describe(&["project"], "Undo file modifications")
        .handler(PROJECT_WORKSPACE, "handle"),
    v4("POST", "/api/v4/project/upload", Require(&["chat"]))
        .operation("api_v1_project_v4_project_upload_19_post")
        .describe(&["project"], "Save a dropped file into a project folder (binary-safe)")
        .handler(PROJECTS, "project_upload"),
    v4("POST", "/api/v4/project/upload-archive", Require(&["chat"]))
        .operation("api_v1_project_v4_project_upload_archive_20_post")
        .describe(&["project"], "Extract a dropped .zip/.tar.gz project archive into a folder")
        .handler(PROJECTS, "project_upload_archive"),
    v4("POST", "/api/v4/project/write", Require(&["chat"]))
        .operation("api_v1_project_v4_project_write_18_post")
        .describe(&["project"], "Write content to a project file")
        .handler(PROJECTS, "project_write"),
    v4("POST", "/api/v4/project/write-approval", Require(&["chat"]))
        .operation("api_v1_project_v4_project_write_approval_10_post")
        .describe(&["project"], "Resolve a pending write-approval prompt")
        .handler(PROJECTS, "project_write_approval"),
    v4("POST", "/api/v4/projects/dags", Require(&["chat"]))
        .operation("admitProjectDag")
        .describe(&["project"], "Admit a native project DAG")
        .handler(PROJECTS, "admitProjectDag"),
    v4("POST", "/api/v4/projects/dags/verify", Require(&["chat"]))
        .operation("verifyProjectDagNode")
        .describe(&["project"], "Verify a project DAG node")
        .handler(PROJECTS, "verifyProjectDagNode"),
    v4("POST", "/api/v4/projects/decisions/<decision_id>/resolve", Require(&["chat"]))
        .operation("resolveProjectDecision")
        .openapi_path("/api/v4/projects/decisions/{decision_id}/resolve")
        .describe(&["project"], "Resolve a project redline")
        .handler(PROJECTS, "resolveProjectDecision"),
    v4("POST", "/api/v4/projects/directives/<directive_id>/revoke", Require(&["chat"]))
        .operation("revokeProjectDirective")
        .openapi_path("/api/v4/projects/directives/{directive_id}/revoke")
        .describe(&["project"], "Revoke a project directive")
        .handler(PROJECTS, "revokeProjectDirective"),
    v4("POST", "/api/v4/projects/memos/<memo_id>/rework", Require(&["chat"]))
        .operation("reworkProjectMemo")
        .openapi_path("/api/v4/projects/memos/{memo_id}/rework")
        .describe(&["project"], "Request project memo rework")
        .handler(PROJECTS, "reworkProjectMemo"),
    v4("GET", "/api/v4/projects/topology-board", Require(&["chat"]))
        .operation("getProjectsTopologyBoard")
        .describe(&["project"], "Read the active project topology")
        .handler(PROJECTS, "getProjectsTopologyBoard"),
];
