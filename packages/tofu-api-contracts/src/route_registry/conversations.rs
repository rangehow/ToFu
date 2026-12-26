//! Conversations, chat streaming, turns, context, and memory routes.

use super::{route, v4, Access::Require, Owner, RouteRegistration};

const CONVERSATIONS_EXT_STOP: Owner = owner!(
    "routes/conversations_ext/stop",
    "routes/conversations/chat_control"
);
const CONVERSATIONS_QUEUE_AND_BRANCHES: Owner = owner!(
    "routes/conversations/queue_and_branches",
    "routes/conversations_ext"
);
const LLM_LIVE_WITH_CONVERSATIONS_CHAT_CONTROL: Owner =
    owner!("routes/llm_live", "routes/conversations/chat_control");
const CONVERSATIONS_EXT_LIVE_GUIDANCE: Owner = owner!(
    "routes/conversations_ext/live_guidance",
    "routes/conversations/chat_control"
);
const LLM_LIVE_WITH_DIRECT_CHAT_BILLING: Owner =
    owner!("routes/llm_live", "routes/llm_live/direct_chat_billing");
const LLM_LIVE_WITH_TASKS: Owner = owner!("routes/llm_live", "routes/tasks");
const MEMORY_WITH_FLAT_CRUD_WORKING_FACTS_HANDLERS: Owner = owner!(
    "routes/memory",
    "routes/memory/flat_crud",
    "routes/memory/working_facts_handlers"
);
const CONVERSATIONS_WITH_EXT: Owner = owner!("routes/conversations", "routes/conversations_ext");
const CONVERSATIONS_SUPERVISION: Owner =
    owner!("routes/conversations/supervision", "routes/conversations");
const WORKSPACE_CHECKPOINTS: Owner = owner!("routes/workspace_checkpoints");
const WORKSPACE_WORKBENCH: Owner = owner!("routes/workspace_workbench");
const WORKSPACE_TERMINAL_WS: Owner = owner!("routes/workspace_terminal_ws");
const CONVERSATIONS_LIFECYCLE_MUTATIONS: Owner = owner!("routes/conversations/lifecycle_mutations");
const MEMORY_WORKING_FACTS_HANDLERS: Owner = owner!("routes/memory/working_facts_handlers");
const CONVERSATIONS_SYNC_PROJECTION: Owner =
    owner!("routes/conversations/sync_projection", "conversation_sse");
const TURN_REVIEW: Owner = owner!("routes/turn_review");
const CONVERSATIONS: Owner = owner!("routes/conversations");
const CONVERSATIONS_READ_LIST: Owner = owner!("routes/conversations/read_list");
const MEMORY_WITH_FLAT_CRUD: Owner = owner!("routes/memory", "routes/memory/flat_crud");

pub(super) const ROUTES: &[RouteRegistration] = &[
    v4("POST", "/api/v4/chat/abort-conv/<conv_id>", Require(&["chat"]))
        .operation("api_v1_chat_v4_chat_abort_conv_11_post")
        .openapi_path("/api/v4/chat/abort-conv/{conv_id}")
        .describe(&["chat"], "api_v1_chat_v4.chat_abort_conv_11")
        .undocumented()
        .handler(CONVERSATIONS_EXT_STOP, "chat_abort_conv"),
    v4("POST", "/api/v4/chat/abort/<task_id>", Require(&["chat"]))
        .operation("api_v1_chat_v4_chat_abort_12_post")
        .openapi_path("/api/v4/chat/abort/{task_id}")
        .describe(&["chat"], "api_v1_chat_v4.chat_abort_12")
        .undocumented()
        .handler(CONVERSATIONS_EXT_STOP, "chat_abort"),
    v4("POST", "/api/v4/chat/autopilot/arm", Require(&["chat"]))
        .operation("api_v1_chat_v4_chat_autopilot_arm_4_post")
        .describe(&["chat"], "api_v1_chat_v4.chat_autopilot_arm_4")
        .undocumented()
        .handler(CONVERSATIONS_QUEUE_AND_BRANCHES, "chat_autopilot_arm"),
    v4("POST", "/api/v4/chat/autopilot/disarm", Require(&["chat"]))
        .operation("api_v1_chat_v4_chat_autopilot_disarm_5_post")
        .describe(&["chat"], "api_v1_chat_v4.chat_autopilot_disarm_5")
        .undocumented()
        .handler(CONVERSATIONS_QUEUE_AND_BRANCHES, "chat_autopilot_disarm"),
    v4("POST", "/api/v4/chat/autopilot/kick", Require(&["chat"]))
        .operation("api_v1_chat_v4_chat_autopilot_kick_6_post")
        .describe(&["chat"], "api_v1_chat_v4.chat_autopilot_kick_6")
        .undocumented()
        .handler(CONVERSATIONS_QUEUE_AND_BRANCHES, "chat_autopilot_kick"),
    v4("GET", "/api/v4/chat/autopilot/report", Require(&["chat"]))
        .operation("api_v1_chat_v4_chat_autopilot_report_7_get")
        .describe(&["chat"], "api_v1_chat_v4.chat_autopilot_report_7")
        .undocumented()
        .handler(CONVERSATIONS_QUEUE_AND_BRANCHES, "chat_autopilot_report"),
    v4("POST", "/api/v4/chat/background-command/<task_id>", Require(&["chat"]))
        .operation("api_v1_chat_v4_chat_background_command_14_post")
        .openapi_path("/api/v4/chat/background-command/{task_id}")
        .describe(&["chat"], "Move the current foreground command into the background")
        .handler(CONVERSATIONS_EXT_STOP, "chat_background_command"),
    v4("POST", "/api/v4/chat/completions", Require(&["chat"]))
        .operation("api_v1_chat_v4_chat_completions_0_post")
        .describe(&["chat"], "Chat completion (Tofu native)")
        .handler(LLM_LIVE_WITH_CONVERSATIONS_CHAT_CONTROL, "chat_completions"),
    v4("GET", "/api/v4/chat/flow-trace/<task_id>", Require(&["chat"]))
        .operation("api_v1_chat_v4_chat_flow_trace_15_get")
        .openapi_path("/api/v4/chat/flow-trace/{task_id}")
        .describe(&["chat"], "api_v1_chat_v4.chat_flow_trace_15")
        .undocumented()
        .handler(CONVERSATIONS_EXT_STOP, "chat_flow_trace"),
    v4("POST", "/api/v4/chat/human-response", Require(&["chat"]))
        .operation("api_v1_chat_v4_chat_human_response_9_post")
        .describe(&["chat"], "api_v1_chat_v4.chat_human_response_9")
        .undocumented()
        .handler(CONVERSATIONS_EXT_LIVE_GUIDANCE, "chat_human_response"),
    v4("POST", "/api/v4/chat/interrupt-command/<task_id>", Require(&["chat"]))
        .operation("api_v1_chat_v4_chat_interrupt_command_13_post")
        .openapi_path("/api/v4/chat/interrupt-command/{task_id}")
        .describe(&["chat"], "api_v1_chat_v4.chat_interrupt_command_13")
        .undocumented()
        .handler(CONVERSATIONS_EXT_STOP, "chat_interrupt_command"),
    v4("DELETE", "/api/v4/chat/queue/<conv_id>", Require(&["chat"]))
        .operation("api_v1_chat_v4_chat_queue_clear_3_delete")
        .openapi_path("/api/v4/chat/queue/{conv_id}")
        .describe(&["chat"], "api_v1_chat_v4.chat_queue_clear_3")
        .undocumented()
        .handler(CONVERSATIONS_QUEUE_AND_BRANCHES, "chat_queue_clear"),
    v4("GET", "/api/v4/chat/queue/<conv_id>", Require(&["chat"]))
        .operation("api_v1_chat_v4_chat_queue_get_1_get")
        .openapi_path("/api/v4/chat/queue/{conv_id}")
        .describe(&["chat"], "api_v1_chat_v4.chat_queue_get_1")
        .undocumented()
        .handler(CONVERSATIONS_QUEUE_AND_BRANCHES, "chat_queue_get"),
    v4("DELETE", "/api/v4/chat/queue/<conv_id>/<queue_id>", Require(&["chat"]))
        .operation("api_v1_chat_v4_chat_queue_remove_2_delete")
        .openapi_path("/api/v4/chat/queue/{conv_id}/{queue_id}")
        .describe(&["chat"], "api_v1_chat_v4.chat_queue_remove_2")
        .undocumented()
        .handler(CONVERSATIONS_QUEUE_AND_BRANCHES, "chat_queue_remove"),
    v4("POST", "/api/v4/chat/stdin-response", Require(&["chat"]))
        .operation("api_v1_chat_v4_chat_stdin_response_8_post")
        .describe(&["chat"], "api_v1_chat_v4.chat_stdin_response_8")
        .undocumented()
        .handler(CONVERSATIONS_EXT_LIVE_GUIDANCE, "chat_stdin_response"),
    v4("POST", "/api/v4/chat/stream-direct", Require(&["chat"]))
        .operation("api_v1_chat_direct_v4_chat_stream_direct_0_post")
        .describe(&["chat"], "Native-async streaming chat (on-loop, single-turn)")
        .handler(LLM_LIVE_WITH_DIRECT_CHAT_BILLING, "chat_stream_direct"),
    v4("PATCH", "/api/v4/chat/tool-state/<conv_id>", Require(&["chat"]))
        .operation("api_v1_chat_v4_chat_tool_state_10_patch")
        .openapi_path("/api/v4/chat/tool-state/{conv_id}")
        .describe(&["chat"], "api_v1_chat_v4.chat_tool_state_10")
        .undocumented()
        .handler(LLM_LIVE_WITH_TASKS, "chat_tool_state"),
    v4("GET", "/api/v4/context", Require(&["agents:memory"]))
        .operation("api_v1_memory_v4_get_user_context_v1_11_get")
        .describe(&["memory"], "Get durable user context")
        .handler(MEMORY_WITH_FLAT_CRUD_WORKING_FACTS_HANDLERS, "get_user_context_v1"),
    v4("POST", "/api/v4/context", Require(&["agents:memory"]))
        .operation("api_v1_memory_v4_create_user_context_v1_13_post")
        .describe(&["memory"], "Create one durable user-context item")
        .handler(MEMORY_WITH_FLAT_CRUD_WORKING_FACTS_HANDLERS, "create_user_context_v1"),
    v4("PUT", "/api/v4/context", Require(&["agents:memory"]))
        .operation("api_v1_memory_v4_put_user_context_v1_12_put")
        .describe(&["memory"], "Replace durable user context")
        .handler(MEMORY_WITH_FLAT_CRUD_WORKING_FACTS_HANDLERS, "put_user_context_v1"),
    v4("DELETE", "/api/v4/context/<item_id>", Require(&["agents:memory"]))
        .operation("api_v1_memory_v4_delete_user_context_v1_15_delete")
        .openapi_path("/api/v4/context/{item_id}")
        .describe(&["memory"], "Delete one durable user-context item")
        .handler(MEMORY_WITH_FLAT_CRUD_WORKING_FACTS_HANDLERS, "delete_user_context_v1"),
    v4("PUT", "/api/v4/context/<item_id>", Require(&["agents:memory"]))
        .operation("api_v1_memory_v4_update_user_context_v1_14_put")
        .openapi_path("/api/v4/context/{item_id}")
        .describe(&["memory"], "Update one durable user-context item")
        .handler(MEMORY_WITH_FLAT_CRUD_WORKING_FACTS_HANDLERS, "update_user_context_v1"),
    v4("POST", "/api/v4/context/changes/<change_id>/undo", Require(&["agents:memory"]))
        .operation("api_v1_memory_v4_undo_user_context_change_v1_16_post")
        .openapi_path("/api/v4/context/changes/{change_id}/undo")
        .describe(&["memory"], "Undo an assistant-learned context change")
        .handler(MEMORY_WITH_FLAT_CRUD_WORKING_FACTS_HANDLERS, "undo_user_context_change_v1"),
    v4("GET", "/api/v4/conversations", Require(&["conversations"]))
        .operation("api_v1_conversations_v4_list_convs_3_get")
        .describe(&["conversations"], "List conversation metadata")
        .handler(CONVERSATIONS_WITH_EXT, "list_convs"),
    v4("POST", "/api/v4/conversations", Require(&["conversations"]))
        .operation("createConversation")
        .describe(&["conversations"], "Create a conversation and optionally start its first turn")
        .handler(CONVERSATIONS_SUPERVISION, "create_conversation"),
    v4("GET", "/api/v4/conversations/snapshot", Require(&["conversations"]))
        .operation("getConversationsSnapshot")
        .describe(&["conversations"], "Batch snapshot of owned conversations with run state, pending questions, and stable state_sig")
        .handler(CONVERSATIONS_SUPERVISION, "conversations_snapshot"),
    v4("GET", "/api/v4/conversations/watches", Require(&["conversations"]))
        .operation("listConversationWatches")
        .describe(&["conversations"], "List active event-driven conversation watch subscriptions")
        .handler(CONVERSATIONS_SUPERVISION, "list_conversation_watches"),
    v4("POST", "/api/v4/conversations/watches", Require(&["conversations"]))
        .operation("createConversationWatch")
        .describe(&["conversations"], "Subscribe a supervisor conversation to conversation lifecycle transitions")
        .handler(CONVERSATIONS_SUPERVISION, "create_conversation_watch"),
    v4("DELETE", "/api/v4/conversations/watches/<watch_id>", Require(&["conversations"]))
        .operation("deleteConversationWatch")
        .openapi_path("/api/v4/conversations/watches/{watch_id}")
        .describe(&["conversations"], "Unsubscribe an active conversation watch subscription")
        .handler(CONVERSATIONS_SUPERVISION, "delete_conversation_watch"),
    v4("GET", "/api/v4/conversations/watch-events", Require(&["conversations"]))
        .operation("streamConversationWatchEvents")
        .describe(&["conversations"], "Stream real-time conversation lifecycle transitions over SSE")
        .raw_success()
        .handler(CONVERSATIONS_SUPERVISION, "stream_conversation_watch_events"),
    v4("GET", "/api/v4/conversations/<conv_id>/tail", Require(&["conversations"]))
        .operation("getConversationTail")
        .openapi_path("/api/v4/conversations/{conv_id}/tail")
        .describe(&["conversations"], "Read compact recent turns, tool summaries, blocking point, and pending questions")
        .handler(CONVERSATIONS_SUPERVISION, "conversation_tail"),
    v4("POST", "/api/v4/conversations/<conv_id>/intervene", Require(&["conversations"]))
        .operation("interveneConversation")
        .openapi_path("/api/v4/conversations/{conv_id}/intervene")
        .describe(&["conversations"], "Intervene on an owned conversation (follow_up, steer, answer, resume, stop, abort)")
        .handler(CONVERSATIONS_SUPERVISION, "intervene_conversation"),
    v4("GET", "/api/v4/conversations/<conv_id>/checkpoints", Require(&["conversations"]))
        .operation("listConversationCheckpoints")
        .openapi_path("/api/v4/conversations/{conv_id}/checkpoints")
        .describe(&["conversations"], "List shadow-git turn checkpoints with changed-file stats")
        .handler(WORKSPACE_CHECKPOINTS, "list_conversation_checkpoints"),
    v4("GET", "/api/v4/conversations/<conv_id>/checkpoints/<checkpoint_id>/diff", Require(&["conversations"]))
        .operation("diffConversationCheckpoint")
        .openapi_path("/api/v4/conversations/{conv_id}/checkpoints/{checkpoint_id}/diff")
        .describe(&["conversations"], "Compute authoritative unified diff for a shadow-git checkpoint")
        .handler(WORKSPACE_CHECKPOINTS, "diff_conversation_checkpoint"),
    v4("POST", "/api/v4/conversations/<conv_id>/checkpoints/<checkpoint_id>/revert-file", Require(&["conversations"]))
        .operation("revertConversationCheckpointFile")
        .openapi_path("/api/v4/conversations/{conv_id}/checkpoints/{checkpoint_id}/revert-file")
        .describe(&["conversations"], "Restore a single workspace-confined file from a shadow-git checkpoint")
        .handler(WORKSPACE_CHECKPOINTS, "revert_conversation_checkpoint_file"),
    v4("POST", "/api/v4/conversations/<conv_id>/checkpoints/<checkpoint_id>/rewind", Require(&["conversations"]))
        .operation("rewindConversationCheckpoint")
        .openapi_path("/api/v4/conversations/{conv_id}/checkpoints/{checkpoint_id}/rewind")
        .describe(&["conversations"], "Rewind workspace to a shadow-git checkpoint (with optional branch snapshot)")
        .handler(WORKSPACE_CHECKPOINTS, "rewind_conversation_checkpoint"),
    v4("GET", "/api/v4/conversations/<conv_id>/workbench/git/status", Require(&["conversations"]))
        .operation("getConversationWorkbenchGitStatus")
        .openapi_path("/api/v4/conversations/{conv_id}/workbench/git/status")
        .describe(&["conversations"], "Inspect git status, branches, worktrees, recent commits, and PR state for a conversation workspace")
        .handler(WORKSPACE_WORKBENCH, "get_workbench_git_status"),
    v4("GET", "/api/v4/conversations/<conv_id>/workbench/git/diff", Require(&["conversations"]))
        .operation("getConversationWorkbenchGitDiff")
        .openapi_path("/api/v4/conversations/{conv_id}/workbench/git/diff")
        .describe(&["conversations"], "Compute scoped git diff (uncommitted, branch, or commit) for a conversation workspace")
        .handler(WORKSPACE_WORKBENCH, "get_workbench_git_diff"),
    v4("POST", "/api/v4/conversations/<conv_id>/workbench/git/stage", Require(&["conversations"]))
        .operation("stageConversationWorkbenchGitFiles")
        .openapi_path("/api/v4/conversations/{conv_id}/workbench/git/stage")
        .describe(&["conversations"], "Stage or unstage workspace-confined paths in git")
        .handler(WORKSPACE_WORKBENCH, "stage_workbench_git_files"),
    v4("POST", "/api/v4/conversations/<conv_id>/workbench/git/branch", Require(&["conversations"]))
        .operation("mutateConversationWorkbenchGitBranch")
        .openapi_path("/api/v4/conversations/{conv_id}/workbench/git/branch")
        .describe(&["conversations"], "Checkout/create branches or create/remove isolated git worktrees for a conversation workspace")
        .handler(WORKSPACE_WORKBENCH, "mutate_workbench_git_branch"),
    v4("POST", "/api/v4/conversations/<conv_id>/workbench/git/commit", Require(&["conversations"]))
        .operation("commitConversationWorkbenchGitChanges")
        .openapi_path("/api/v4/conversations/{conv_id}/workbench/git/commit")
        .describe(&["conversations"], "Commit, push, and optionally open a GitHub pull request for a conversation workspace")
        .handler(WORKSPACE_WORKBENCH, "commit_workbench_git_changes"),
    v4("GET", "/api/v4/conversations/<conv_id>/workbench/files", Require(&["conversations"]))
        .operation("listConversationWorkbenchFiles")
        .openapi_path("/api/v4/conversations/{conv_id}/workbench/files")
        .describe(&["conversations"], "List and fuzzy-filter workspace files for quick picker and @file mentions")
        .handler(WORKSPACE_WORKBENCH, "list_workbench_files"),
    v4("GET", "/api/v4/conversations/<conv_id>/workbench/file", Require(&["conversations"]))
        .operation("readConversationWorkbenchFile")
        .openapi_path("/api/v4/conversations/{conv_id}/workbench/file")
        .describe(&["conversations"], "Read a confined workspace file slice with line numbers")
        .handler(WORKSPACE_WORKBENCH, "read_workbench_file"),
    v4("GET", "/api/v4/conversations/<conv_id>/workbench/search", Require(&["conversations"]))
        .operation("searchConversationWorkbenchCode")
        .openapi_path("/api/v4/conversations/{conv_id}/workbench/search")
        .describe(&["conversations"], "Search text across files in a conversation workspace")
        .handler(WORKSPACE_WORKBENCH, "search_workbench_code"),
    v4("GET", "/api/v4/conversations/<conv_id>/workbench/scripts", Require(&["conversations"]))
        .operation("listConversationWorkbenchScripts")
        .openapi_path("/api/v4/conversations/{conv_id}/workbench/scripts")
        .describe(&["conversations"], "Discover runnable project scripts from t3.json, tofu.toolchains.json, package.json, Makefile, and Cargo.toml")
        .handler(WORKSPACE_WORKBENCH, "list_workbench_scripts"),
    v4("GET", "/api/v4/conversations/<conv_id>/terminal/ws", Require(&["conversations"]))
        .operation("connectConversationWorkspaceTerminalWs")
        .openapi_path("/api/v4/conversations/{conv_id}/terminal/ws")
        .describe(&["conversations"], "Upgrade to an authenticated interactive workspace terminal WebSocket")
        .handler(WORKSPACE_TERMINAL_WS, "workspace_terminal_ws"),
    v4("DELETE", "/api/v4/conversations/<conv_id>", Require(&["conversations"]))
        .operation("api_v1_conversations_v4_delete_conv_16_delete")
        .openapi_path("/api/v4/conversations/{conv_id}")
        .describe(&["conversations"], "Move a conversation to recoverable trash")
        .handler(CONVERSATIONS_WITH_EXT, "delete_conv"),
    v4("GET", "/api/v4/conversations/<conv_id>", Require(&["conversations"]))
        .operation("api_v1_conversations_v4_get_conv_7_get")
        .openapi_path("/api/v4/conversations/{conv_id}")
        .describe(&["conversations"], "api_v1_conversations_v4.get_conv_7")
        .undocumented()
        .handler(CONVERSATIONS_WITH_EXT, "get_conv"),
    v4("POST", "/api/v4/conversations/<conv_id>/clone", Require(&["conversations"]))
        .operation("api_v1_conversations_v4_clone_conv_18_post")
        .openapi_path("/api/v4/conversations/{conv_id}/clone")
        .describe(&["conversations"], "Clone a settled conversation atomically")
        .handler(CONVERSATIONS_WITH_EXT, "clone_conv"),
    v4("POST", "/api/v4/conversations/<conv_id>/compact", Require(&["conversations"]))
        .operation("api_v1_conversations_v4_compact_conversation_22_post")
        .openapi_path("/api/v4/conversations/{conv_id}/compact")
        .describe(&["conversations"], "Compact a conversation's context")
        .handler(CONVERSATIONS_LIFECYCLE_MUTATIONS, "compact_conversation"),
    v4("POST", "/api/v4/conversations/<conv_id>/clear-session", Require(&["conversations"]))
        .operation("api_v1_conversations_v4_clear_session_post")
        .openapi_path("/api/v4/conversations/{conv_id}/clear-session")
        .describe(&["conversations"], "Clear a conversation view into a fresh session epoch without breaking background continuity")
        .handler(CONVERSATIONS_LIFECYCLE_MUTATIONS, "clear_session"),
    v4("DELETE", "/api/v4/conversations/<conv_id>/compact/scheduled/<request_id>", Require(&["conversations"]))
        .operation("api_v1_conversations_v4_cancel_scheduled_compaction_23_delete")
        .openapi_path("/api/v4/conversations/{conv_id}/compact/scheduled/{request_id}")
        .describe(&["conversations"], "Cancel a scheduled working-view compaction")
        .handler(CONVERSATIONS_LIFECYCLE_MUTATIONS, "cancel_scheduled_compaction"),
    v4("GET", "/api/v4/conversations/<conv_id>/compactions", Require(&["conversations"]))
        .operation("api_v1_conversations_v4_list_compactions_20_get")
        .openapi_path("/api/v4/conversations/{conv_id}/compactions")
        .describe(&["conversations"], "api_v1_conversations_v4.list_compactions_20")
        .undocumented()
        .handler(CONVERSATIONS_LIFECYCLE_MUTATIONS, "list_compactions"),
    v4("GET", "/api/v4/conversations/<conv_id>/compactions/<archive_id>", Require(&["conversations"]))
        .operation("api_v1_conversations_v4_get_compaction_21_get")
        .openapi_path("/api/v4/conversations/{conv_id}/compactions/{archive_id}")
        .describe(&["conversations"], "api_v1_conversations_v4.get_compaction_21")
        .undocumented()
        .handler(CONVERSATIONS_LIFECYCLE_MUTATIONS, "get_compaction"),
    v4("GET", "/api/v4/conversations/<conv_id>/debug-messages", Require(&["conversations"]))
        .operation("api_v1_conversations_v4_debug_messages_10_get")
        .openapi_path("/api/v4/conversations/{conv_id}/debug-messages")
        .describe(&["conversations"], "api_v1_conversations_v4.debug_messages_10")
        .undocumented()
        .handler(CONVERSATIONS_WITH_EXT, "debug_messages"),
    v4("GET", "/api/v4/conversations/<conv_id>/diagnostic", Require(&["conversations"]))
        .operation("api_v1_conversations_v4_get_conv_diagnostic_6_get")
        .openapi_path("/api/v4/conversations/{conv_id}/diagnostic")
        .describe(&["conversations"], "Read bounded conversation diagnostic bytes")
        .handler(CONVERSATIONS_WITH_EXT, "get_conv_diagnostic"),
    v4("GET", "/api/v4/conversations/<conv_id>/export", Require(&["conversations"]))
        .operation("api_v1_conversations_v4_export_conv_11_get")
        .openapi_path("/api/v4/conversations/{conv_id}/export")
        .describe(&["conversations"], "Export one conversation as a complete Markdown transcript")
        .raw_success()
        .handler(CONVERSATIONS_WITH_EXT, "export_conv"),
    v4("POST", "/api/v4/conversations/<conv_id>/generate-title", Require(&["conversations"]))
        .operation("api_v1_conversations_v4_generate_conv_title_15_post")
        .openapi_path("/api/v4/conversations/{conv_id}/generate-title")
        .describe(&["conversations"], "api_v1_conversations_v4.generate_conv_title_15")
        .undocumented()
        .handler(CONVERSATIONS_WITH_EXT, "generate_conv_title"),
    v4("GET", "/api/v4/conversations/<conv_id>/messages/by-id/<msg_id>/activity", Require(&["conversations"]))
        .operation("api_v1_conversations_v4_get_message_activity_8_get")
        .openapi_path("/api/v4/conversations/{conv_id}/messages/by-id/{msg_id}/activity")
        .describe(&["conversations"], "api_v1_conversations_v4.get_message_activity_8")
        .undocumented()
        .handler(CONVERSATIONS_WITH_EXT, "get_message_activity"),
    v4("GET", "/api/v4/conversations/<conv_id>/preview", Require(&["conversations"]))
        .operation("api_v1_conversations_v4_conv_preview_9_get")
        .openapi_path("/api/v4/conversations/{conv_id}/preview")
        .describe(&["conversations"], "api_v1_conversations_v4.conv_preview_9")
        .undocumented()
        .handler(CONVERSATIONS_WITH_EXT, "conv_preview"),
    v4("POST", "/api/v4/conversations/<conv_id>/restore", Require(&["conversations"]))
        .operation("api_v1_conversations_v4_restore_conv_17_post")
        .openapi_path("/api/v4/conversations/{conv_id}/restore")
        .describe(&["conversations"], "Restore a deleted conversation")
        .handler(CONVERSATIONS_WITH_EXT, "restore_conv"),
    v4("PATCH", "/api/v4/conversations/<conv_id>/settings", Require(&["conversations"]))
        .operation("api_v1_conversations_v4_patch_conv_settings_12_patch")
        .openapi_path("/api/v4/conversations/{conv_id}/settings")
        .describe(&["conversations"], "api_v1_conversations_v4.patch_conv_settings_12")
        .undocumented()
        .handler(CONVERSATIONS_WITH_EXT, "patch_conv_settings"),
    v4("PATCH", "/api/v4/conversations/<conv_id>/settings/resolve", Require(&["conversations"]))
        .operation("api_v1_conversations_v4_patch_resolved_conv_settings_13_patch")
        .openapi_path("/api/v4/conversations/{conv_id}/settings/resolve")
        .describe(&["conversations"], "Resolve and persist conversation settings in one request")
        .handler(CONVERSATIONS_WITH_EXT, "patch_resolved_conv_settings"),
    v4("PATCH", "/api/v4/conversations/<conv_id>/title", Require(&["conversations"]))
        .operation("api_v1_conversations_v4_rename_conv_14_patch")
        .openapi_path("/api/v4/conversations/{conv_id}/title")
        .describe(&["conversations"], "api_v1_conversations_v4.rename_conv_14")
        .undocumented()
        .handler(CONVERSATIONS_WITH_EXT, "rename_conv"),
    v4("GET", "/api/v4/conversations/<conv_id>/working-facts", Require(&["chat"]))
        .operation("api_v1_working_facts_v4_read_working_facts_v1_0_get")
        .openapi_path("/api/v4/conversations/{conv_id}/working-facts")
        .describe(&["memory"], "Read conversation working facts")
        .handler(MEMORY_WORKING_FACTS_HANDLERS, "read_working_facts_v1"),
    v4("POST", "/api/v4/conversations/<conv_id>/working-facts", Require(&["chat"]))
        .operation("api_v1_working_facts_v4_update_working_facts_v1_1_post")
        .openapi_path("/api/v4/conversations/{conv_id}/working-facts")
        .describe(&["memory"], "Propose, correct, confirm or retract a conversation fact")
        .handler(MEMORY_WORKING_FACTS_HANDLERS, "update_working_facts_v1"),
    v4("GET", "/api/v4/conversations/<conv_id>/working-facts/consumers", Require(&["chat"]))
        .operation("api_v1_working_facts_v4_read_working_fact_consumers_v1_2_get")
        .openapi_path("/api/v4/conversations/{conv_id}/working-facts/consumers")
        .describe(&["memory"], "Read tasks dependent on conversation working facts")
        .handler(MEMORY_WORKING_FACTS_HANDLERS, "read_working_fact_consumers_v1"),
    route("GET", "/api/v4/conversations/<conversation_id>/events", Require(&["chat"]))
        .contract("tofu.conversation-sync/v3")
        .operation("conversationSyncEvents")
        .openapi_path("/api/v4/conversations/{conversationId}/events")
        .describe(&[], "")
        .undocumented()
        .handler(CONVERSATIONS_SYNC_PROJECTION, "conversation_sync_events"),
    v4("DELETE", "/api/v4/conversations/<conversation_id>/queue", Require(&["chat"]))
        .operation("api_v1_conversations_v4_queue_clear_delete")
        .openapi_path("/api/v4/conversations/{conversationId}/queue")
        .describe(
            &["chat"],
            "Clear queued items for a conversation (supports ?scope=pending to clear unmaterialized backlog without 409 queue_busy)",
        )
        .handler(CONVERSATIONS_QUEUE_AND_BRANCHES, "conversation_queue_clear"),
    route("DELETE", "/api/v4/conversations/<conversation_id>/queue/<queue_id>", Require(&["chat"]))
        .contract("tofu.conversation-sync/v3")
        .operation("conversationQueueCancel")
        .openapi_path("/api/v4/conversations/{conversationId}/queue/{queueId}")
        .describe(&[], "")
        .undocumented()
        .handler(CONVERSATIONS_SYNC_PROJECTION, "conversation_queue_cancel_v3"),
    route("GET", "/api/v4/conversations/<conversation_id>/sync", Require(&["chat"]))
        .contract("tofu.conversation-sync/v3")
        .operation("conversationSyncSnapshot")
        .openapi_path("/api/v4/conversations/{conversationId}/sync")
        .describe(&[], "")
        .undocumented()
        .handler(CONVERSATIONS_SYNC_PROJECTION, "conversation_sync_snapshot"),
    route("POST", "/api/v4/conversations/<conversation_id>/turns", Require(&["chat"]))
        .contract("tofu.conversation-sync/v3")
        .operation("conversationTurnCreate")
        .openapi_path("/api/v4/conversations/{conversationId}/turns")
        .describe(&[], "")
        .undocumented()
        .handler(CONVERSATIONS_SYNC_PROJECTION, "conversation_turn_create_v3"),
    route("GET", "/api/v4/conversations/<conversation_id>/turns/<turn_id>", Require(&["chat"]))
        .contract("tofu.conversation-sync/v3")
        .operation("conversationTurnRead")
        .openapi_path("/api/v4/conversations/{conversationId}/turns/{turnId}")
        .describe(&[], "")
        .undocumented()
        .handler(CONVERSATIONS_SYNC_PROJECTION, "conversation_turn_read"),
    route("PATCH", "/api/v4/conversations/<conversation_id>/turns/<turn_id>", Require(&["chat"]))
        .contract("tofu.conversation-sync/v3")
        .operation("conversationTurnUpdate")
        .openapi_path("/api/v4/conversations/{conversationId}/turns/{turnId}")
        .describe(&[], "")
        .undocumented()
        .handler(CONVERSATIONS_SYNC_PROJECTION, "conversation_turn_update_v3"),
    route("POST", "/api/v4/conversations/<conversation_id>/turns/<turn_id>/attempts", Require(&["chat"]))
        .contract("tofu.conversation-sync/v3")
        .operation("conversationAttemptCreate")
        .openapi_path("/api/v4/conversations/{conversationId}/turns/{turnId}/attempts")
        .describe(&[], "")
        .undocumented()
        .handler(CONVERSATIONS_SYNC_PROJECTION, "conversation_attempt_create_v3"),
    route("POST", "/api/v4/conversations/<conversation_id>/turns/<turn_id>/file-changes/redo", Require(&["chat"]))
        .contract("tofu.conversation-sync/v3")
        .operation("conversationFileChangesRedo")
        .openapi_path("/api/v4/conversations/{conversationId}/turns/{turnId}/file-changes/redo")
        .describe(&[], "")
        .undocumented()
        .handler(CONVERSATIONS_SYNC_PROJECTION, "conversation_file_changes_redo_v3"),
    route("POST", "/api/v4/conversations/<conversation_id>/turns/<turn_id>/file-changes/undo", Require(&["chat"]))
        .contract("tofu.conversation-sync/v3")
        .operation("conversationFileChangesUndo")
        .openapi_path("/api/v4/conversations/{conversationId}/turns/{turnId}/file-changes/undo")
        .describe(&[], "")
        .undocumented()
        .handler(CONVERSATIONS_SYNC_PROJECTION, "conversation_file_changes_undo_v3"),
    route("GET", "/api/v4/conversations/<conversation_id>/turns/<turn_id>/images/<int:image_index>", Require(&["chat"]))
        .contract("tofu.conversation-sync/v3")
        .operation("conversationTurnImage")
        .openapi_path("/api/v4/conversations/{conversationId}/turns/{turnId}/images/{imageIndex}")
        .describe(&[], "")
        .undocumented()
        .handler(CONVERSATIONS_SYNC_PROJECTION, "conversation_turn_image"),
    route("POST", "/api/v4/conversations/<conversation_id>/turns/<turn_id>/lanes", Require(&["chat"]))
        .contract("tofu.conversation-sync/v3")
        .operation("conversationLaneCreate")
        .openapi_path("/api/v4/conversations/{conversationId}/turns/{turnId}/lanes")
        .describe(&[], "")
        .undocumented()
        .handler(CONVERSATIONS_SYNC_PROJECTION, "conversation_lane_create_v3"),
    route("DELETE", "/api/v4/conversations/<conversation_id>/turns/<turn_id>/lanes/<lane_id>", Require(&["chat"]))
        .contract("tofu.conversation-sync/v3")
        .operation("conversationLaneDelete")
        .openapi_path("/api/v4/conversations/{conversationId}/turns/{turnId}/lanes/{laneId}")
        .describe(&[], "")
        .undocumented()
        .handler(CONVERSATIONS_SYNC_PROJECTION, "conversation_lane_delete_v3"),
    route("POST", "/api/v4/conversations/<conversation_id>/turns/<turn_id>/perception", Require(&["chat"]))
        .contract("tofu.conversation-sync/v3")
        .operation("conversationTurnPerceptionRecord")
        .openapi_path("/api/v4/conversations/{conversationId}/turns/{turnId}/perception")
        .describe(&[], "")
        .undocumented()
        .handler(CONVERSATIONS_SYNC_PROJECTION, "conversation_turn_perception_record_v3"),
    route("POST", "/api/v4/conversations/<conversation_id>/turns/<turn_id>/plan/execute", Require(&["chat"]))
        .contract("tofu.conversation-sync/v3")
        .operation("conversationPlanExecute")
        .openapi_path("/api/v4/conversations/{conversationId}/turns/{turnId}/plan/execute")
        .describe(&[], "")
        .undocumented()
        .handler(CONVERSATIONS_SYNC_PROJECTION, "conversation_plan_execute_v3"),
    v4("GET", "/api/v4/conversations/<conversation_id>/turns/<turn_id>/review", Require(&["chat"]))
        .operation("api_v1_turn_review_v4_read_turn_review_v1_0_get")
        .openapi_path("/api/v4/conversations/{conversation_id}/turns/{turn_id}/review")
        .describe(&["conversations"], "Read ordinary Turn owner acceptance")
        .handler(TURN_REVIEW, "read_turn_review_v1"),
    v4("POST", "/api/v4/conversations/<conversation_id>/turns/<turn_id>/review", Require(&["chat"]))
        .operation("api_v1_turn_review_v4_update_turn_review_v1_1_post")
        .openapi_path("/api/v4/conversations/{conversation_id}/turns/{turn_id}/review")
        .describe(&["conversations"], "Save Turn requirements or an owner judgment of declared output versions")
        .handler(TURN_REVIEW, "update_turn_review_v1"),
    route("GET", "/api/v4/conversations/<conversation_id>/turns/<turn_id>/tool-effects/<operation_id>", Require(&["chat"]))
        .contract("tofu.conversation-sync/v3")
        .operation("conversationToolEffectInspection")
        .openapi_path("/api/v4/conversations/{conversationId}/turns/{turnId}/tool-effects/{operationId}")
        .describe(&[], "")
        .undocumented()
        .handler(CONVERSATIONS_SYNC_PROJECTION, "conversation_tool_effect_inspection"),
    route("GET", "/api/v4/conversations/<conversation_id>/turns/<turn_id>/tool-results/<int:round_index>", Require(&["chat"]))
        .contract("tofu.conversation-sync/v3")
        .operation("conversationTurnToolResult")
        .openapi_path("/api/v4/conversations/{conversationId}/turns/{turnId}/tool-results/{roundIndex}")
        .describe(&[], "")
        .undocumented()
        .handler(CONVERSATIONS_SYNC_PROJECTION, "conversation_turn_tool_result"),
    route("GET", "/api/v4/conversations/<conversation_id>/turns/<turn_id>/usage-recovery", Require(&["chat"]))
        .contract("tofu.conversation-sync/v3")
        .operation("conversationUsageRecovery")
        .openapi_path("/api/v4/conversations/{conversationId}/turns/{turnId}/usage-recovery")
        .describe(&[], "")
        .undocumented()
        .handler(CONVERSATIONS_SYNC_PROJECTION, "conversation_usage_recovery_v3"),
    route("POST", "/api/v4/conversations/<conversation_id>/turns/<turn_id>/usage-recovery", Require(&["chat"]))
        .contract("tofu.conversation-sync/v3")
        .operation("conversationRecoverUsage")
        .openapi_path("/api/v4/conversations/{conversationId}/turns/{turnId}/usage-recovery")
        .describe(&[], "")
        .undocumented()
        .handler(CONVERSATIONS_SYNC_PROJECTION, "conversation_recover_usage_v3"),
    route("POST", "/api/v4/conversations/<conversation_id>/turns/delete", Require(&["chat"]))
        .contract("tofu.conversation-sync/v3")
        .operation("conversationTurnsDelete")
        .openapi_path("/api/v4/conversations/{conversationId}/turns/delete")
        .describe(&[], "")
        .undocumented()
        .handler(CONVERSATIONS_SYNC_PROJECTION, "conversation_turns_delete_v3"),
    route("GET", "/api/v4/conversations/<conversation_id>/turns/history", Require(&["chat"]))
        .contract("tofu.conversation-sync/v3")
        .operation("conversationTurnHistoryPage")
        .openapi_path("/api/v4/conversations/{conversationId}/turns/history")
        .describe(&[], "")
        .undocumented()
        .handler(CONVERSATIONS_SYNC_PROJECTION, "conversation_turn_history_page"),
    route("GET", "/api/v4/conversations/<conversation_id>/turns/rounds", Require(&["chat"]))
        .contract("tofu.conversation-sync/v3")
        .operation("conversationRoundDirectory")
        .openapi_path("/api/v4/conversations/{conversationId}/turns/rounds")
        .describe(&[], "")
        .undocumented()
        .handler(CONVERSATIONS_SYNC_PROJECTION, "conversation_round_directory"),
    route("POST", "/api/v4/conversations/<conversation_id>/turns/settled", Require(&["chat"]))
        .contract("tofu.conversation-sync/v3")
        .operation("conversationSettledTurnAppend")
        .openapi_path("/api/v4/conversations/{conversationId}/turns/settled")
        .describe(&[], "")
        .undocumented()
        .handler(CONVERSATIONS_SYNC_PROJECTION, "conversation_settled_turn_append_v3"),
    v4("POST", "/api/v4/conversations/branches/classify", Require(&["conversations"]))
        .operation("api_v1_conversations_v4_classify_branch_2_post")
        .describe(&["conversations"], "Classify a branch title")
        .handler(CONVERSATIONS, "classify_branch"),
    v4("POST", "/api/v4/conversations/config/resolve", Require(&["conversations"]))
        .operation("api_v1_conversations_v4_resolve_config_route_0_post")
        .describe(&["conversations"], "Resolve runtime configuration for a conversation command")
        .handler(CONVERSATIONS, "resolve_config_route"),
    v4("GET", "/api/v4/conversations/pending-resume", Require(&["conversations"]))
        .operation("api_v1_conversations_v4_list_pending_resume_4_get")
        .describe(&["conversations"], "List conversations interrupted by the last server stop")
        .handler(CONVERSATIONS_WITH_EXT, "list_pending_resume"),
    v4("POST", "/api/v4/conversations/pending-resume/dismiss", Require(&["conversations"]))
        .operation("api_v1_conversations_v4_dismiss_pending_resume_route_5_post")
        .describe(&["conversations"], "Dismiss the pending-resume boot hint")
        .handler(CONVERSATIONS_WITH_EXT, "dismiss_pending_resume_route"),
    v4("GET", "/api/v4/conversations/search", Require(&["conversations"]))
        .operation("api_v1_conversations_v4_search_convs_19_get")
        .describe(&["conversations"], "api_v1_conversations_v4.search_convs_19")
        .undocumented()
        .handler(CONVERSATIONS_READ_LIST, "search_convs"),
    v4("POST", "/api/v4/conversations/settings/resolve", Require(&["conversations"]))
        .operation("api_v1_conversations_v4_resolve_settings_route_1_post")
        .describe(&["conversations"], "Resolve settings for persistence")
        .handler(CONVERSATIONS, "resolve_settings_route"),
    v4("GET", "/api/v4/memory", Require(&["agents:memory"]))
        .operation("api_v1_memory_v4_list_memories_v1_0_get")
        .describe(&["memory"], "List memories")
        .handler(MEMORY_WITH_FLAT_CRUD_WORKING_FACTS_HANDLERS, "list_memories_v1"),
    v4("POST", "/api/v4/memory", Require(&["agents:memory"]))
        .operation("api_v1_memory_v4_create_memory_v1_2_post")
        .describe(&["memory"], "Create a memory")
        .handler(MEMORY_WITH_FLAT_CRUD_WORKING_FACTS_HANDLERS, "create_memory_v1"),
    v4("GET", "/api/v4/memory/search", Require(&["agents:memory"]))
        .operation("api_v1_memory_v4_search_memories_v1_get")
        .describe(&["memory"], "Hybrid BM25+HNSW semantic memory search")
        .handler(MEMORY_WITH_FLAT_CRUD, "search_memories_v1"),
    v4("POST", "/api/v4/memory/<memory_id>/promote", Require(&["agents:memory"]))
        .operation("api_v1_memory_v4_promote_memory_v1_post")
        .openapi_path("/api/v4/memory/{memory_id}/promote")
        .describe(&["memory"], "Promote repeated experience memory to a Skill or Rule")
        .handler(MEMORY_WITH_FLAT_CRUD, "promote_memory_v1"),
    v4("DELETE", "/api/v4/memory/<memory_id>", Require(&["agents:memory"]))
        .operation("api_v1_memory_v4_delete_memory_v1_4_delete")
        .openapi_path("/api/v4/memory/{memory_id}")
        .describe(&["memory"], "Delete a memory")
        .handler(MEMORY_WITH_FLAT_CRUD_WORKING_FACTS_HANDLERS, "delete_memory_v1"),
    v4("GET", "/api/v4/memory/<memory_id>", Require(&["agents:memory"]))
        .operation("api_v1_memory_v4_get_memory_v1_1_get")
        .openapi_path("/api/v4/memory/{memory_id}")
        .describe(&["memory"], "Get one memory")
        .handler(MEMORY_WITH_FLAT_CRUD_WORKING_FACTS_HANDLERS, "get_memory_v1"),
    v4("PUT", "/api/v4/memory/<memory_id>", Require(&["agents:memory"]))
        .operation("api_v1_memory_v4_update_memory_v1_3_put")
        .openapi_path("/api/v4/memory/{memory_id}")
        .describe(&["memory"], "Update a memory")
        .handler(MEMORY_WITH_FLAT_CRUD_WORKING_FACTS_HANDLERS, "update_memory_v1"),
    v4("POST", "/api/v4/memory/<memory_id>/toggle", Require(&["agents:memory"]))
        .operation("api_v1_memory_v4_toggle_memory_v1_6_post")
        .openapi_path("/api/v4/memory/{memory_id}/toggle")
        .describe(&["memory"], "Enable / disable a memory")
        .handler(MEMORY_WITH_FLAT_CRUD_WORKING_FACTS_HANDLERS, "toggle_memory_v1"),
    v4("GET", "/api/v4/memory/actions/clear", Require(&["agents:memory"]))
        .operation("api_v1_memory_v4_preview_clear_memories_v1_7_get")
        .describe(&["memory"], "Preview clearing visible experience memories")
        .handler(MEMORY_WITH_FLAT_CRUD_WORKING_FACTS_HANDLERS, "preview_clear_memories_v1"),
    v4("POST", "/api/v4/memory/actions/clear", Require(&["agents:memory"]))
        .operation("api_v1_memory_v4_clear_memories_v1_8_post")
        .describe(&["memory"], "Clear visible experience memories")
        .handler(MEMORY_WITH_FLAT_CRUD_WORKING_FACTS_HANDLERS, "clear_memories_v1"),
    v4("POST", "/api/v4/memory/merge", Require(&["agents:memory"]))
        .operation("api_v1_memory_v4_merge_memories_v1_5_post")
        .describe(&["memory"], "Merge multiple memories")
        .handler(MEMORY_WITH_FLAT_CRUD_WORKING_FACTS_HANDLERS, "merge_memories_v1"),
];
