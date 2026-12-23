//! Messaging channels, global router, myday, daily reports, and adapters routes.

use super::{v4, Access::Public, Access::Require, Owner, RouteRegistration};

const ATTENTION: Owner = owner!("routes/attention/mod");
const ADAPTER: Owner = owner!("routes/adapter");
const CHANNELS_WITH_WECHAT_WECHAT_BRIDGE: Owner = owner!(
    "routes/channels",
    "routes/channels/wechat",
    "routes/channels/wechat_bridge"
);
const CHANNELS_WITH_FEISHU_BRIDGE: Owner =
    owner!("routes/channels", "routes/channels/feishu_bridge");
const CHANNELS: Owner = owner!("routes/channels");
const CHANNELS_WITH_TELEGRAM_BRIDGE: Owner =
    owner!("routes/channels", "routes/channels/telegram_bridge");
const CHANNELS_WITH_WEBHOOK_BRIDGE: Owner =
    owner!("routes/channels", "routes/channels/webhook_bridge");
const DAILY_REPORT: Owner = owner!("routes/daily_report");
const MYDAY: Owner = owner!("routes/myday", "routes/myday/decomposition");
const ROUTER_WITH_OFFICE_REPORTS: Owner =
    owner!("routes/router/mod", "routes/router/office_reports");
const ROUTER_WITH_OFFICE_PAYROLL: Owner =
    owner!("routes/router/mod", "routes/router/office_payroll");

pub(super) const ROUTES: &[RouteRegistration] = &[
    v4("DELETE", "/api/v4/adapter/accounts", Require(&["admin"]))
        .operation("api_v1_adapter_v4_adapter_account_delete_route_6_delete")
        .describe(&["capabilities"], "Delete one account from an agent-local subscription adapter")
        .handler(ADAPTER, "adapter_account_delete_route"),
    v4("POST", "/api/v4/adapter/ensure", Require(&["admin"]))
        .operation("api_v1_adapter_v4_adapter_ensure_route_1_post")
        .describe(&["capabilities"], "Bring the subscription adapter up on one agent (admin)")
        .handler(ADAPTER, "adapter_ensure_route"),
    v4("POST", "/api/v4/adapter/oauth/callback", Require(&["admin"]))
        .operation("api_v1_adapter_v4_adapter_oauth_callback_route_5_post")
        .describe(&["capabilities"], "Submit a manual callback to an agent-local OAuth session")
        .handler(ADAPTER, "adapter_oauth_callback_route"),
    v4("POST", "/api/v4/adapter/oauth/start", Require(&["admin"]))
        .operation("api_v1_adapter_v4_adapter_oauth_start_route_3_post")
        .describe(&["capabilities"], "Start a subscription login inside an agent-local adapter")
        .handler(ADAPTER, "adapter_oauth_start_route"),
    v4("GET", "/api/v4/adapter/oauth/status", Require(&["admin"]))
        .operation("api_v1_adapter_v4_adapter_oauth_status_route_4_get")
        .describe(&["capabilities"], "Poll an agent-local subscription OAuth session")
        .handler(ADAPTER, "adapter_oauth_status_route"),
    v4("GET", "/api/v4/adapter/status", Require(&["capabilities"]))
        .operation("api_v1_adapter_v4_adapter_status_route_0_get")
        .describe(&["capabilities"], "Subscription-adapter state per online agent")
        .handler(ADAPTER, "adapter_status_route"),
    v4("POST", "/api/v4/adapter/stop", Require(&["admin"]))
        .operation("api_v1_adapter_v4_adapter_stop_route_2_post")
        .describe(&["capabilities"], "Stop the subscription adapter on one agent (admin)")
        .handler(ADAPTER, "adapter_stop_route"),
    v4("GET", "/api/v4/attention", Require(&["conversations"]))
        .operation("api_v1_attention_v4_attention_read_get")
        .describe(&["router"], "Read the unified owner-scoped attention queue across blocking gates, decisions, owner actions, exceptions, and deliverables")
        .handler(ATTENTION, "attention_read"),
    v4("POST", "/api/v4/attention/act", Require(&["conversations"]))
        .operation("api_v1_attention_v4_attention_act_post")
        .describe(&["router"], "Execute one audited inline owner action on an attention item by delegating to its canonical write authority")
        .handler(ATTENTION, "attention_act"),
    v4("GET", "/api/v4/channels/audit", Require(&["conversations"]))
        .operation("api_v1_channels_v4_list_channel_audit_v1_22_get")
        .describe(&["channels"], "List what Tofu recorded for other people on the owner's behalf, newest first")
        .handler(CHANNELS_WITH_WECHAT_WECHAT_BRIDGE, "list_channel_audit_v1"),
    v4("GET", "/api/v4/channels/dx", Require(&["conversations"]))
        .operation("api_v1_channels_v4_get_dx_account_v1_0_get")
        .describe(&["channels"], "Read the 大象 channel account configuration and status")
        .handler(CHANNELS_WITH_WECHAT_WECHAT_BRIDGE, "get_dx_account_v1"),
    v4("PUT", "/api/v4/channels/dx", Require(&["admin"]))
        .operation("api_v1_channels_v4_update_dx_account_v1_1_put")
        .describe(&["channels"], "Enable/disable the 大象 account, choose its login MIS or its command chat")
        .handler(CHANNELS_WITH_WECHAT_WECHAT_BRIDGE, "update_dx_account_v1"),
    v4("POST", "/api/v4/channels/dx/command-chat", Require(&["admin"]))
        .operation("api_v1_channels_v4_create_dx_command_chat_v1_2_post")
        .describe(&["channels"], "Create the owner's single-member 'Tofu Router' command chat group")
        .handler(CHANNELS_WITH_WECHAT_WECHAT_BRIDGE, "create_dx_command_chat_v1"),
    v4("GET", "/api/v4/channels/dx/threads", Require(&["conversations"]))
        .operation("api_v1_channels_v4_list_dx_threads_v1_3_get")
        .describe(&["channels"], "List 大象 threads with their ingress mode and reply policy")
        .handler(CHANNELS_WITH_WECHAT_WECHAT_BRIDGE, "list_dx_threads_v1"),
    v4("PUT", "/api/v4/channels/dx/threads/<thread_key>", Require(&["conversations"]))
        .operation("api_v1_channels_v4_update_dx_thread_v1_4_put")
        .openapi_path("/api/v4/channels/dx/threads/{thread_key}")
        .describe(&["channels"], "Set a 大象 thread's ingress mode, reply policy (null restores the default) or owner note")
        .handler(CHANNELS_WITH_WECHAT_WECHAT_BRIDGE, "update_dx_thread_v1"),
    v4("GET", "/api/v4/channels/feishu", Require(&["conversations"]))
        .operation("api_v1_channels_v4_account_feishu_v1_26_get")
        .describe(&["channels"], "Read the 飞书 bot account: status, owner, pairing code or login code")
        .handler(CHANNELS_WITH_FEISHU_BRIDGE, "account_feishu_v1"),
    v4("PUT", "/api/v4/channels/feishu", Require(&["admin"]))
        .operation("api_v1_channels_v4_update_account_feishu_v1_27_put")
        .describe(&["channels"], "Enable/disable the 飞书 bot account, set its app ID and secret, pair its owner or start a login")
        .handler(CHANNELS_WITH_FEISHU_BRIDGE, "update_account_feishu_v1"),
    v4("POST", "/api/v4/channels/feishu/inbound", Public)
        .operation("api_v1_channels_v4_feishu_inbound_v1_40_post")
        .describe(&["channels"], "Ingest a Feishu event callback payload into the canonical channel pipeline")
        .handler(CHANNELS_WITH_FEISHU_BRIDGE, "feishu_inbound_v1"),
    v4("GET", "/api/v4/channels/feishu/threads", Require(&["conversations"]))
        .operation("api_v1_channels_v4_threads_feishu_v1_28_get")
        .describe(&["channels"], "List 飞书 threads with their ingress mode and reply policy")
        .handler(CHANNELS_WITH_FEISHU_BRIDGE, "threads_feishu_v1"),
    v4("PUT", "/api/v4/channels/feishu/threads/<thread_key>", Require(&["conversations"]))
        .operation("api_v1_channels_v4_update_thread_feishu_v1_29_put")
        .openapi_path("/api/v4/channels/feishu/threads/{thread_key}")
        .describe(&["channels"], "Set a 飞书 thread's ingress mode or reply policy (null restores the default)")
        .handler(CHANNELS_WITH_FEISHU_BRIDGE, "update_thread_feishu_v1"),
    v4("GET", "/api/v4/channels/github", Require(&["conversations"]))
        .operation("api_v1_channels_v4_get_github_account_v1_5_get")
        .describe(&["channels"], "Read the GitHub channel account configuration, status and poll schedule")
        .handler(CHANNELS_WITH_WECHAT_WECHAT_BRIDGE, "get_github_account_v1"),
    v4("PUT", "/api/v4/channels/github", Require(&["admin"]))
        .operation("api_v1_channels_v4_update_github_account_v1_6_put")
        .describe(&["channels"], "Enable/disable the GitHub account, set its token or credential vault entry, or its API base URL")
        .handler(CHANNELS_WITH_WECHAT_WECHAT_BRIDGE, "update_github_account_v1"),
    v4("GET", "/api/v4/channels/github/threads", Require(&["conversations"]))
        .operation("api_v1_channels_v4_list_github_threads_v1_7_get")
        .describe(&["channels"], "List GitHub issue and pull request threads with their mode and reply policy")
        .handler(CHANNELS_WITH_WECHAT_WECHAT_BRIDGE, "list_github_threads_v1"),
    v4("PUT", "/api/v4/channels/github/threads/<path:thread_key>", Require(&["conversations"]))
        .operation("api_v1_channels_v4_update_github_thread_v1_8_put")
        .openapi_path("/api/v4/channels/github/threads/{thread_key}")
        .describe(&["channels"], "Set a GitHub thread's ingress mode, reply policy (null restores the default) or owner note")
        .handler(CHANNELS_WITH_WECHAT_WECHAT_BRIDGE, "update_github_thread_v1"),
    v4("GET", "/api/v4/channels/outbox", Require(&["conversations"]))
        .operation("api_v1_channels_v4_list_channel_outbox_v1_21_get")
        .describe(&["channels"], "List active channel outbox items (drafts, queue, unknown, failed)")
        .handler(CHANNELS_WITH_WECHAT_WECHAT_BRIDGE, "list_channel_outbox_v1"),
    v4("POST", "/api/v4/channels/outbox/<item_id>/approve", Require(&["conversations"]))
        .operation("api_v1_channels_v4_approve_channel_outbox_v1_24_post")
        .openapi_path("/api/v4/channels/outbox/{item_id}/approve")
        .describe(&["channels"], "Approve a draft outbox item (owner decision)")
        .handler(CHANNELS_WITH_WECHAT_WECHAT_BRIDGE, "approve_channel_outbox_v1"),
    v4("GET", "/api/v4/channels/outbox/<item_id>/attachments/<int:index>", Require(&["conversations"]))
        .operation("api_v1_channels_v4_channel_outbox_attachment_v1_23_get")
        .openapi_path("/api/v4/channels/outbox/{item_id}/attachments/{index}")
        .describe(&["channels"], "Read an original image attached to an outbox item (a draft's thumbnail)")
        .raw_success()
        .handler(CHANNELS_WITH_WECHAT_WECHAT_BRIDGE, "channel_outbox_attachment_v1"),
    v4("POST", "/api/v4/channels/outbox/<item_id>/discard", Require(&["conversations"]))
        .operation("api_v1_channels_v4_discard_channel_outbox_v1_25_post")
        .openapi_path("/api/v4/channels/outbox/{item_id}/discard")
        .describe(&["channels"], "Discard a draft, queued or failed outbox item")
        .handler(CHANNELS_WITH_WECHAT_WECHAT_BRIDGE, "discard_channel_outbox_v1"),
    v4("POST", "/api/v4/channels/outbox/<item_id>/retry", Require(&["conversations"]))
        .operation("api_v1_channels_v4_retry_channel_outbox_v1_39_post")
        .openapi_path("/api/v4/channels/outbox/{item_id}/retry")
        .describe(&["channels"], "Explicitly retry a held unknown or failed outbox item (owner decision)")
        .handler(CHANNELS, "retry_channel_outbox_v1"),
    v4("GET", "/api/v4/channels/qq", Require(&["conversations"]))
        .operation("api_v1_channels_v4_account_qq_v1_13_get")
        .describe(&["channels"], "Read the QQ bot account: status, owner, pairing code or login code")
        .handler(CHANNELS_WITH_WECHAT_WECHAT_BRIDGE, "account_qq_v1"),
    v4("PUT", "/api/v4/channels/qq", Require(&["admin"]))
        .operation("api_v1_channels_v4_update_account_qq_v1_14_put")
        .describe(&["channels"], "Enable/disable the QQ bot account, set its app ID and secret, pair its owner or start a login")
        .handler(CHANNELS_WITH_WECHAT_WECHAT_BRIDGE, "update_account_qq_v1"),
    v4("GET", "/api/v4/channels/qq/threads", Require(&["conversations"]))
        .operation("api_v1_channels_v4_threads_qq_v1_15_get")
        .describe(&["channels"], "List QQ threads with their ingress mode and reply policy")
        .handler(CHANNELS_WITH_WECHAT_WECHAT_BRIDGE, "threads_qq_v1"),
    v4("PUT", "/api/v4/channels/qq/threads/<thread_key>", Require(&["conversations"]))
        .operation("api_v1_channels_v4_update_thread_qq_v1_16_put")
        .openapi_path("/api/v4/channels/qq/threads/{thread_key}")
        .describe(&["channels"], "Set a QQ thread's ingress mode or reply policy (null restores the default)")
        .handler(CHANNELS_WITH_WECHAT_WECHAT_BRIDGE, "update_thread_qq_v1"),
    v4("GET", "/api/v4/channels/registry", Require(&["conversations"]))
        .operation("api_v1_channels_v4_registry_v1_38_get")
        .describe(&["channels"], "List registered channels and their rendering/protocol capabilities")
        .handler(CHANNELS, "channels_registry_v1"),
    v4("GET", "/api/v4/channels/telegram", Require(&["conversations"]))
        .operation("api_v1_channels_v4_account_telegram_v1_30_get")
        .describe(&["channels"], "Read the Telegram bot account: status, owner, pairing code or login code")
        .handler(CHANNELS_WITH_TELEGRAM_BRIDGE, "account_telegram_v1"),
    v4("PUT", "/api/v4/channels/telegram", Require(&["admin"]))
        .operation("api_v1_channels_v4_update_account_telegram_v1_31_put")
        .describe(&["channels"], "Enable/disable the Telegram bot account, set its app ID and secret, pair its owner or start a login")
        .handler(CHANNELS_WITH_TELEGRAM_BRIDGE, "update_account_telegram_v1"),
    v4("GET", "/api/v4/channels/telegram/threads", Require(&["conversations"]))
        .operation("api_v1_channels_v4_threads_telegram_v1_32_get")
        .describe(&["channels"], "List Telegram threads with their ingress mode and reply policy")
        .handler(CHANNELS_WITH_TELEGRAM_BRIDGE, "threads_telegram_v1"),
    v4("PUT", "/api/v4/channels/telegram/threads/<thread_key>", Require(&["conversations"]))
        .operation("api_v1_channels_v4_update_thread_telegram_v1_33_put")
        .openapi_path("/api/v4/channels/telegram/threads/{thread_key}")
        .describe(&["channels"], "Set a Telegram thread's ingress mode or reply policy (null restores the default)")
        .handler(CHANNELS_WITH_TELEGRAM_BRIDGE, "update_thread_telegram_v1"),
    v4("GET", "/api/v4/channels/wechat", Require(&["conversations"]))
        .operation("api_v1_channels_v4_account_wechat_v1_17_get")
        .describe(&["channels"], "Read the 微信 bot account: status, owner, pairing code or login code")
        .handler(CHANNELS_WITH_WECHAT_WECHAT_BRIDGE, "account_wechat_v1"),
    v4("PUT", "/api/v4/channels/wechat", Require(&["admin"]))
        .operation("api_v1_channels_v4_update_account_wechat_v1_18_put")
        .describe(&["channels"], "Enable/disable the 微信 bot account, set its app ID and secret, pair its owner or start a login")
        .handler(CHANNELS_WITH_WECHAT_WECHAT_BRIDGE, "update_account_wechat_v1"),
    v4("GET", "/api/v4/channels/wechat/threads", Require(&["conversations"]))
        .operation("api_v1_channels_v4_threads_wechat_v1_19_get")
        .describe(&["channels"], "List 微信 threads with their ingress mode and reply policy")
        .handler(CHANNELS_WITH_WECHAT_WECHAT_BRIDGE, "threads_wechat_v1"),
    v4("PUT", "/api/v4/channels/wechat/threads/<thread_key>", Require(&["conversations"]))
        .operation("api_v1_channels_v4_update_thread_wechat_v1_20_put")
        .openapi_path("/api/v4/channels/wechat/threads/{thread_key}")
        .describe(&["channels"], "Set a 微信 thread's ingress mode or reply policy (null restores the default)")
        .handler(CHANNELS_WITH_WECHAT_WECHAT_BRIDGE, "update_thread_wechat_v1"),
    v4("GET", "/api/v4/channels/webhook", Require(&["conversations"]))
        .operation("api_v1_channels_v4_account_webhook_v1_34_get")
        .describe(&["channels"], "Read the Webhook bot account: status, owner, pairing code or login code")
        .handler(CHANNELS_WITH_WEBHOOK_BRIDGE, "account_webhook_v1"),
    v4("PUT", "/api/v4/channels/webhook", Require(&["admin"]))
        .operation("api_v1_channels_v4_update_account_webhook_v1_35_put")
        .describe(&["channels"], "Enable/disable the Webhook bot account, set its app ID and secret, pair its owner or start a login")
        .handler(CHANNELS_WITH_WEBHOOK_BRIDGE, "update_account_webhook_v1"),
    v4("POST", "/api/v4/channels/webhook/inbound", Public)
        .operation("api_v1_channels_v4_webhook_inbound_v1_41_post")
        .describe(&["channels"], "Ingest a signed generic Webhook inbound event into the canonical channel pipeline")
        .handler(CHANNELS_WITH_WEBHOOK_BRIDGE, "webhook_inbound_v1"),
    v4("GET", "/api/v4/channels/webhook/threads", Require(&["conversations"]))
        .operation("api_v1_channels_v4_threads_webhook_v1_36_get")
        .describe(&["channels"], "List Webhook threads with their ingress mode and reply policy")
        .handler(CHANNELS_WITH_WEBHOOK_BRIDGE, "threads_webhook_v1"),
    v4("PUT", "/api/v4/channels/webhook/threads/<thread_key>", Require(&["conversations"]))
        .operation("api_v1_channels_v4_update_thread_webhook_v1_37_put")
        .openapi_path("/api/v4/channels/webhook/threads/{thread_key}")
        .describe(&["channels"], "Set a Webhook thread's ingress mode or reply policy (null restores the default)")
        .handler(CHANNELS_WITH_WEBHOOK_BRIDGE, "update_thread_webhook_v1"),
    v4("GET", "/api/v4/channels/wecom", Require(&["conversations"]))
        .operation("api_v1_channels_v4_account_wecom_v1_9_get")
        .describe(&["channels"], "Read the 企业微信 bot account: status, owner, pairing code or login code")
        .handler(CHANNELS_WITH_WECHAT_WECHAT_BRIDGE, "account_wecom_v1"),
    v4("PUT", "/api/v4/channels/wecom", Require(&["admin"]))
        .operation("api_v1_channels_v4_update_account_wecom_v1_10_put")
        .describe(&["channels"], "Enable/disable the 企业微信 bot account, set its app ID and secret, pair its owner or start a login")
        .handler(CHANNELS_WITH_WECHAT_WECHAT_BRIDGE, "update_account_wecom_v1"),
    v4("GET", "/api/v4/channels/wecom/threads", Require(&["conversations"]))
        .operation("api_v1_channels_v4_threads_wecom_v1_11_get")
        .describe(&["channels"], "List 企业微信 threads with their ingress mode and reply policy")
        .handler(CHANNELS_WITH_WECHAT_WECHAT_BRIDGE, "threads_wecom_v1"),
    v4("PUT", "/api/v4/channels/wecom/threads/<thread_key>", Require(&["conversations"]))
        .operation("api_v1_channels_v4_update_thread_wecom_v1_12_put")
        .openapi_path("/api/v4/channels/wecom/threads/{thread_key}")
        .describe(&["channels"], "Set a 企业微信 thread's ingress mode or reply policy (null restores the default)")
        .handler(CHANNELS_WITH_WECHAT_WECHAT_BRIDGE, "update_thread_wecom_v1"),
    v4("POST", "/api/v4/daily-report", Require(&["conversations"]))
        .operation("api_v1_daily_report_v4_generate_daily_report_0_post")
        .describe(&["v4"], "api_v1_daily_report_v4.generate_daily_report_0")
        .undocumented()
        .handler(DAILY_REPORT, "generate_daily_report"),
    v4("GET", "/api/v4/daily-report/<date_str>", Require(&["conversations"]))
        .operation("api_v1_daily_report_v4_get_cached_report_1_get")
        .openapi_path("/api/v4/daily-report/{date_str}")
        .describe(&["v4"], "api_v1_daily_report_v4.get_cached_report_1")
        .undocumented()
        .handler(DAILY_REPORT, "get_cached_report"),
    v4("POST", "/api/v4/daily-report/backfill/<date_str>", Require(&["conversations"]))
        .operation("api_v1_daily_report_v4_backfill_report_2_post")
        .openapi_path("/api/v4/daily-report/backfill/{date_str}")
        .describe(&["v4"], "api_v1_daily_report_v4.backfill_report_2")
        .undocumented()
        .handler(DAILY_REPORT, "backfill_report"),
    v4("GET", "/api/v4/daily-report/calendar/<int:year>/<int:month>", Require(&["conversations"]))
        .operation("api_v1_daily_report_v4_get_calendar_month_3_get")
        .openapi_path("/api/v4/daily-report/calendar/{year}/{month}")
        .describe(&["v4"], "api_v1_daily_report_v4.get_calendar_month_3")
        .handler(DAILY_REPORT, "get_calendar_month"),
    v4("GET", "/api/v4/daily-report/conv-count/<date_str>", Require(&["conversations"]))
        .operation("api_v1_daily_report_v4_get_conv_count_8_get")
        .openapi_path("/api/v4/daily-report/conv-count/{date_str}")
        .describe(&["v4"], "api_v1_daily_report_v4.get_conv_count_8")
        .undocumented()
        .handler(DAILY_REPORT, "get_conv_count"),
    v4("POST", "/api/v4/daily-report/generate", Require(&["conversations"]))
        .operation("api_v1_daily_report_v4_start_generation_11_post")
        .describe(&["v4"], "api_v1_daily_report_v4.start_generation_11")
        .undocumented()
        .handler(DAILY_REPORT, "start_generation"),
    v4("DELETE", "/api/v4/daily-report/inherited-todo", Require(&["conversations"]))
        .operation("api_v1_daily_report_v4_delete_inherited_todo_7_delete")
        .describe(&["v4"], "api_v1_daily_report_v4.delete_inherited_todo_7")
        .undocumented()
        .handler(DAILY_REPORT, "delete_inherited_todo"),
    v4("POST", "/api/v4/daily-report/inherited-todo", Require(&["conversations"]))
        .operation("api_v1_daily_report_v4_delete_inherited_todo_7_post")
        .describe(&["v4"], "api_v1_daily_report_v4.delete_inherited_todo_7")
        .undocumented()
        .handler(DAILY_REPORT, "delete_inherited_todo"),
    v4("PATCH", "/api/v4/daily-report/inherited-todo-toggle", Require(&["conversations"]))
        .operation("api_v1_daily_report_v4_toggle_inherited_todo_6_patch")
        .describe(&["v4"], "api_v1_daily_report_v4.toggle_inherited_todo_6")
        .undocumented()
        .handler(DAILY_REPORT, "toggle_inherited_todo"),
    v4("GET", "/api/v4/daily-report/status/<date_str>", Require(&["conversations"]))
        .operation("api_v1_daily_report_v4_get_generation_status_12_get")
        .openapi_path("/api/v4/daily-report/status/{date_str}")
        .describe(&["v4"], "api_v1_daily_report_v4.get_generation_status_12")
        .undocumented()
        .handler(DAILY_REPORT, "get_generation_status"),
    v4("DELETE", "/api/v4/daily-report/task", Require(&["conversations"]))
        .operation("api_v1_daily_report_v4_delete_manual_task_10_delete")
        .describe(&["v4"], "api_v1_daily_report_v4.delete_manual_task_10")
        .undocumented()
        .handler(DAILY_REPORT, "delete_manual_task"),
    v4("POST", "/api/v4/daily-report/task", Require(&["conversations"]))
        .operation("api_v1_daily_report_v4_add_manual_task_9_post")
        .describe(&["v4"], "api_v1_daily_report_v4.add_manual_task_9")
        .undocumented()
        .handler(DAILY_REPORT, "add_manual_task"),
    v4("PATCH", "/api/v4/daily-report/task-status", Require(&["conversations"]))
        .operation("api_v1_daily_report_v4_update_task_status_4_patch")
        .describe(&["v4"], "api_v1_daily_report_v4.update_task_status_4")
        .undocumented()
        .handler(DAILY_REPORT, "update_task_status"),
    v4("PATCH", "/api/v4/daily-report/todo-toggle", Require(&["conversations"]))
        .operation("api_v1_daily_report_v4_toggle_tomorrow_todo_5_patch")
        .describe(&["v4"], "api_v1_daily_report_v4.toggle_tomorrow_todo_5")
        .undocumented()
        .handler(DAILY_REPORT, "toggle_tomorrow_todo"),
    v4("GET", "/api/v4/myday/goals", Require(&["conversations"]))
        .operation("api_v1_myday_v4_myday_goals_read_0_get")
        .describe(&["myday"], "Read the owner's My Day goals with item states and progress")
        .handler(MYDAY, "myday_goals_read"),
    v4("POST", "/api/v4/myday/goals", Require(&["conversations"]))
        .operation("api_v1_myday_v4_myday_goal_create_1_post")
        .describe(&["myday"], "Create an owner goal")
        .handler(MYDAY, "myday_goal_create"),
    v4("PATCH", "/api/v4/myday/goals/<goal_id>", Require(&["conversations"]))
        .operation("api_v1_myday_v4_myday_goal_update_2_patch")
        .openapi_path("/api/v4/myday/goals/{goal_id}")
        .describe(&["myday"], "Edit, archive or restore a goal")
        .handler(MYDAY, "myday_goal_update"),
    v4("POST", "/api/v4/myday/goals/<goal_id>/decompose", Require(&["conversations"]))
        .operation("api_v1_myday_v4_myday_goal_decompose_7_post")
        .openapi_path("/api/v4/myday/goals/{goal_id}/decompose")
        .describe(&["myday"], "Run or join the decomposition of a goal into suggested items")
        .handler(MYDAY, "myday_goal_decompose"),
    v4("POST", "/api/v4/myday/goals/<goal_id>/items", Require(&["conversations"]))
        .operation("api_v1_myday_v4_myday_goal_item_add_3_post")
        .openapi_path("/api/v4/myday/goals/{goal_id}/items")
        .describe(&["myday"], "Add an owner item to a goal")
        .handler(MYDAY, "myday_goal_item_add"),
    v4("DELETE", "/api/v4/myday/goals/<goal_id>/items/<item_id>", Require(&["conversations"]))
        .operation("api_v1_myday_v4_myday_goal_item_remove_5_delete")
        .openapi_path("/api/v4/myday/goals/{goal_id}/items/{item_id}")
        .describe(&["myday"], "Remove an owner item or dismiss a suggestion")
        .handler(MYDAY, "myday_goal_item_remove"),
    v4("PATCH", "/api/v4/myday/goals/<goal_id>/items/<item_id>", Require(&["conversations"]))
        .operation("api_v1_myday_v4_myday_goal_item_update_4_patch")
        .openapi_path("/api/v4/myday/goals/{goal_id}/items/{item_id}")
        .describe(&["myday"], "Set an item status (manual), edit it, accept a suggestion or follow Worker evidence")
        .handler(MYDAY, "myday_goal_item_update"),
    v4("DELETE", "/api/v4/myday/goals/<goal_id>/link", Require(&["conversations"]))
        .operation("api_v1_myday_v4_myday_goal_unlink_9_delete")
        .openapi_path("/api/v4/myday/goals/{goal_id}/link")
        .describe(&["myday"], "Remove a goal's request mapping")
        .handler(MYDAY, "myday_goal_unlink"),
    v4("POST", "/api/v4/myday/goals/<goal_id>/link", Require(&["conversations"]))
        .operation("api_v1_myday_v4_myday_goal_link_8_post")
        .openapi_path("/api/v4/myday/goals/{goal_id}/link")
        .describe(&["myday"], "Map a goal to one of the owner's Coordinator requests")
        .handler(MYDAY, "myday_goal_link"),
    v4("POST", "/api/v4/myday/goals/<goal_id>/suggestions", Require(&["conversations"]))
        .operation("api_v1_myday_v4_myday_goal_suggestions_6_post")
        .openapi_path("/api/v4/myday/goals/{goal_id}/suggestions")
        .describe(&["myday"], "Accept or dismiss every pending suggestion of a goal")
        .handler(MYDAY, "myday_goal_suggestions"),
    v4("GET", "/api/v4/myday/requests", Require(&["conversations"]))
        .operation("api_v1_myday_v4_myday_requests_read_10_get")
        .describe(&["myday"], "List the owner's recent Coordinator requests a goal can map to")
        .handler(MYDAY, "myday_requests_read"),
    v4("GET", "/api/v4/router", Require(&["conversations"]))
        .operation("api_v1_router_v4_router_read_0_get")
        .describe(&["router"], "Read the owner's Global Router binding without creating it")
        .handler(ROUTER_WITH_OFFICE_REPORTS, "router_read"),
    v4("POST", "/api/v4/router", Require(&["conversations"]))
        .operation("api_v1_router_v4_router_ensure_1_post")
        .describe(&["router"], "Ensure the owner's Global Router home and conversation exist, with health checks on")
        .handler(ROUTER_WITH_OFFICE_REPORTS, "router_ensure"),
    v4("GET", "/api/v4/router/instructions", Require(&["conversations"]))
        .operation("api_v1_router_v4_router_instructions_5_get")
        .describe(&["router"], "Read a page of standing instructions, or one with its applications")
        .handler(ROUTER_WITH_OFFICE_REPORTS, "router_instructions"),
    v4("POST", "/api/v4/router/instructions/cancel", Require(&["conversations"]))
        .operation("api_v1_router_v4_router_instruction_cancel_6_post")
        .describe(&["router"], "Cancel a standing instruction; already forwarded work keeps its authority")
        .handler(ROUTER_WITH_OFFICE_REPORTS, "router_instruction_cancel"),
    v4("POST", "/api/v4/router/instructions/pause", Require(&["conversations"]))
        .operation("api_v1_router_v4_router_instruction_pause_7_post")
        .describe(&["router"], "Pause a standing instruction; it applies again only after resume")
        .handler(ROUTER_WITH_OFFICE_REPORTS, "router_instruction_pause"),
    v4("POST", "/api/v4/router/instructions/resume", Require(&["conversations"]))
        .operation("api_v1_router_v4_router_instruction_resume_8_post")
        .describe(&["router"], "Resume a paused standing instruction; a cancelled one stays cancelled")
        .handler(ROUTER_WITH_OFFICE_REPORTS, "router_instruction_resume"),
    v4("GET", "/api/v4/router/office", Require(&["conversations"]))
        .operation("api_v1_router_v4_router_office_read_10_get")
        .describe(&["router"], "Read the owner's office facts; streamId and seq order the office.fact push frames after them")
        .handler(ROUTER_WITH_OFFICE_REPORTS, "router_office_read"),
    v4("GET", "/api/v4/router/office/payroll", Require(&["conversations"]))
        .operation("api_v1_router_v4_router_office_payroll_read_get")
        .describe(&["router"], "Read the owner's real daily project & staff payroll breakdown for the office")
        .handler(ROUTER_WITH_OFFICE_PAYROLL, "router_office_payroll_read"),
    v4("GET", "/api/v4/router/owner-delegation", Require(&["conversations"]))
        .operation("api_v1_router_v4_router_owner_delegation_read_16_get")
        .describe(&["router"], "Read the owner's standing delegation to their leads and its audit log")
        .handler(ROUTER_WITH_OFFICE_REPORTS, "router_owner_delegation_read"),
    v4("POST", "/api/v4/router/owner-delegation", Require(&["admin"]))
        .operation("api_v1_router_v4_router_owner_delegation_18_post")
        .describe(&["router"], "Restore or revoke the owner's standing delegation to every lead")
        .handler(ROUTER_WITH_OFFICE_REPORTS, "router_owner_delegation"),
    v4("GET", "/api/v4/router/owner-delegation/history", Require(&["conversations"]))
        .operation("api_v1_router_v4_router_owner_delegation_history_17_get")
        .describe(&["router"], "Query every delegated action ever recorded for the owner")
        .handler(ROUTER_WITH_OFFICE_REPORTS, "router_owner_delegation_history"),
    v4("GET", "/api/v4/router/portfolio", Require(&["conversations"]))
        .operation("api_v1_router_v4_router_portfolio_read_13_get")
        .describe(&["router"], "Read the portfolio review switch and the promised/delivered value ledger")
        .handler(ROUTER_WITH_OFFICE_REPORTS, "router_portfolio_read"),
    v4("POST", "/api/v4/router/portfolio/review", Require(&["agents:scheduler"]))
        .operation("api_v1_router_v4_router_portfolio_review_14_post")
        .describe(&["router"], "Pause or resume the portfolio review's automatic initiative starts")
        .handler(ROUTER_WITH_OFFICE_REPORTS, "router_portfolio_review"),
    v4("GET", "/api/v4/router/projects", Require(&["conversations"]))
        .operation("api_v1_router_v4_router_projects_read_15_get")
        .describe(&["router"], "Read a page of the owner's projects with each Project Router's live activity")
        .handler(ROUTER_WITH_OFFICE_REPORTS, "router_projects_read"),
    v4("POST", "/api/v4/router/questions/confirm-default", Require(&["conversations"]))
        .operation("api_v1_router_v4_router_question_confirm_default_19_post")
        .describe(&["router"], "Settle an open non-blocking owner question on its stated default; nothing is sent to the lead")
        .handler(ROUTER_WITH_OFFICE_REPORTS, "router_question_confirm_default"),
    v4("POST", "/api/v4/router/session-model", Require(&["conversations"]))
        .operation("api_v1_router_v4_router_session_model_4_post")
        .describe(&["router"], "Change one owned session's model, preserving its context, grant and checkout")
        .handler(ROUTER_WITH_OFFICE_REPORTS, "router_session_model"),
    v4("GET", "/api/v4/router/watchdog", Require(&["conversations"]))
        .operation("api_v1_router_v4_router_watchdog_read_9_get")
        .describe(&["router"], "Read the owner's Router Watchdog binding and review without creating it")
        .handler(ROUTER_WITH_OFFICE_REPORTS, "router_watchdog_read"),
    v4("POST", "/api/v4/router/watchdog", Require(&["conversations"]))
        .operation("api_v1_router_v4_router_watchdog_ensure_11_post")
        .describe(&["router"], "Ensure the owner's health checks: the Router Watchdog conversation and, unless the owner chose otherwise, its periodic review")
        .handler(ROUTER_WITH_OFFICE_REPORTS, "router_watchdog_ensure"),
    v4("POST", "/api/v4/router/watchdog/review", Require(&["agents:scheduler"]))
        .operation("api_v1_router_v4_router_watchdog_review_12_post")
        .describe(&["router"], "Enable or disable the Router Watchdog's periodic review and set its cadence")
        .handler(ROUTER_WITH_OFFICE_REPORTS, "router_watchdog_review"),
    v4("GET", "/api/v4/router/worker-model", Require(&["conversations"]))
        .operation("api_v1_router_v4_router_worker_model_read_2_get")
        .describe(&["router"], "Read the Worker model of a bound Router (Global or Project) without changing it")
        .handler(ROUTER_WITH_OFFICE_REPORTS, "router_worker_model_read"),
    v4("POST", "/api/v4/router/worker-model", Require(&["conversations"]))
        .operation("api_v1_router_v4_router_worker_model_3_post")
        .describe(&["router"], "Set or clear the Worker model tiers or thinking depth of a bound Router (Global or Project)")
        .handler(ROUTER_WITH_OFFICE_REPORTS, "router_worker_model"),
];
