//! Serde types generated from Tofu's machine-readable contracts.
//!
//! Every `generated_*` module is produced by an in-repo generator from the
//! contract named in its header; edit the contract and regenerate, never the
//! module. `wire` holds the hand-written serde helpers those modules share.

pub mod acceptance_records;
pub mod account_patch;
pub mod account_read;
pub mod password_session;
pub mod automation_agent;
pub mod automation_flow;
pub mod continuation_policy;
pub mod conversation_dispatch;
pub mod conversation_task_read;
pub mod desktop_device_waits;
pub mod scheduled_compaction;
pub mod desktop_pairing;
pub mod document_attachments;
pub mod paper_library;
pub mod image_attachments;
pub mod ui_language;
pub mod turn_attachments;
pub mod turn_steer;
pub mod video_attachments;
pub mod generated_api_v1;
pub mod generated_events_v1;
pub mod legacy_json;
pub mod live_guidance;
pub mod headless_client_sqlite;
pub mod headless_completion_sqlite;
pub mod integration_execution;
pub mod assignment_publication;
pub mod orchestration_control_recovery;
pub mod orchestration_human_gate;
pub mod orchestration_parallel_control;
pub mod orchestration_passive_loop;
pub mod orchestration_role_chain;
pub mod orchestration_subflow;
pub mod pending_guidance;
pub mod project_dispatch;
pub mod coordinator_board;
pub mod coordinator_deadline;
pub mod coordinator_report;
pub mod coordinator_report_files;
pub mod project_file_completion;
pub mod project_file_grant;
pub mod project_model_settlement;
pub mod project_dispatch_cutover;
pub mod project_responsibility;
pub mod router_report_notice;
pub mod research_discovery;
pub mod research_discovery_birth;
pub mod research_protocol_draft;
pub mod direct_model_pricing;
pub mod research_analysis_resume;
pub mod research_review_dispatch;
pub mod research_survey_map;
pub mod scheduler_owner_control;
pub mod scheduler_run_history;
pub mod swarm_native_dispatch;
pub mod swarm_result_watch;
pub mod timer_management;
pub mod trading_replay_read;
pub mod utc;
pub mod wire;
pub mod tool_archive_records;
pub mod working_facts_records;
