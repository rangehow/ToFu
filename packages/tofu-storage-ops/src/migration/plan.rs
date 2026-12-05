//! Pure-Rust offline SQLite -> Tofu-DB migration plan (`PLAN` v29 + `PLAN_SHA256`).

use serde_json::{json, Map, Value};

use crate::codecs::{canonical_json_ascii, sha256_hex};
use crate::migration::helpers::{
    metadata_policy_json, retired_large_tables_json, retired_tables_json,
    PROJECT_BRAIN_CONSUMED_TABLES,
};
use crate::rpc::{RpcError, RpcResult};

fn op_list(session: &Map<String, Value>, key: &str) -> Vec<Value> {
    session
        .get(key)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

fn op_str(session: &Map<String, Value>, key: &str) -> String {
    session
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned()
}

fn concat_ops(session: &Map<String, Value>, keys: &[&str]) -> Value {
    let mut out = Vec::new();
    for k in keys {
        out.extend(op_list(session, k));
    }
    Value::Array(out)
}

fn join_snaps(session: &Map<String, Value>, keys: &[&str]) -> Value {
    let parts: Vec<String> = keys.iter().map(|k| op_str(session, k)).collect();
    Value::String(parts.join(";"))
}

pub fn build_plan(payload: &Value) -> RpcResult<Value> {
    let ops = payload
        .get("operator_session")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value("operator_session is required"))?;
    let retired_ns = payload
        .get("retired_namespace")
        .and_then(Value::as_str)
        .unwrap_or("migration.retired_sqlite.v1");
    let retired_max_rows = payload
        .get("retired_max_rows")
        .and_then(Value::as_i64)
        .unwrap_or(50_000);
    let retired_max_bytes = payload
        .get("retired_max_bytes")
        .and_then(Value::as_i64)
        .unwrap_or(512 * 1024 * 1024);
    let retired_large_ns = payload
        .get("retired_large_namespace")
        .and_then(Value::as_str)
        .unwrap_or("migration.retired_sqlite_parts.v1");
    let retired_large_limits = payload
        .get("retired_large_limits")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let mut conv_ops = op_list(ops, "conversationOperations");
    conv_ops.push(json!("conversation.get"));
    conv_ops.push(json!("conversation.list"));
    conv_ops.push(json!("conversation.count"));

    let tombstone_ops: Vec<Value> = op_list(ops, "turnOperations")
        .into_iter()
        .filter(|v| {
            v.as_str()
                .is_some_and(|s| s.starts_with("migration.turn.tombstone."))
        })
        .collect();

    let mut attempt_event_ops: Vec<Value> = op_list(ops, "attemptEventOperations")
        .into_iter()
        .filter(|v| v.as_str() != Some("migration.attempt.event.verify_batch"))
        .collect();
    attempt_event_ops.extend(op_list(ops, "attemptEventUploadOperations"));

    let receipt_v2_ops: Vec<Value> = op_list(ops, "commandReceiptOperations")
        .into_iter()
        .filter(|v| {
            v.as_str().is_some_and(|s| {
                s.starts_with("migration.command.receipt.")
                    && s != "migration.command.receipt.restore_batch"
                    && s != "migration.command.receipt.verify_batch"
            })
        })
        .collect();

    let legacy_receipt_ops: Vec<Value> = op_list(ops, "commandReceiptOperations")
        .into_iter()
        .filter(|v| {
            v.as_str()
                .is_some_and(|s| s.starts_with("migration.legacy.receipt."))
        })
        .collect();

    let storage_event_ops: Vec<Value> = op_list(ops, "storageEventOperations")
        .into_iter()
        .filter(|v| v.as_str() != Some("migration.storage.event.verify_batch"))
        .collect();

    let sync_event_ops: Vec<Value> = op_list(ops, "conversationSyncEventOperations")
        .into_iter()
        .filter(|v| v.as_str() != Some("migration.conversation.sync.event.verify_batch"))
        .collect();

    let legacy_pb_policy = json!({
        "consumedTables": PROJECT_BRAIN_CONSUMED_TABLES,
        "fold": "watch-intent-into-projection;execution-history-dropped",
        "semantics": "one-legacy-migrated-event-per-owner-project;exact-native-cutover-fold",
    });

    let mut domains: Vec<Value> = vec![
        json!({
            "name": "tenant_users",
            "tables": [{
                "name": "tenant_users",
                "keys": ["id"],
                "columns": [
                    "id", "owner_user_id", "email", "password_hash",
                    "display_name", "role", "status", "created_at",
                    "last_login_at", "email_verified", "metadata",
                ],
            }],
            "operations": op_list(ops, "tenantUserOperations"),
            "verification": op_str(ops, "tenantUserSnapshot"),
        }),
        json!({
            "name": "trash",
            "tables": [
                {"name": "storage_conversation_trash", "keys": ["conversation_id", "user_id"],
                 "columns": ["conversation_id", "user_id", "title", "messages_json", "created_at_ms",
                             "updated_at_ms", "settings_json", "msg_count", "rev", "deleted_at_ms"]},
                {"name": "storage_conversation_trash_turns", "keys": ["conversation_id", "user_id", "turn_id"],
                 "columns": ["conversation_id", "user_id", "turn_id", "lane_id", "parent_turn_id", "ordinal",
                             "actor", "kind", "run_id", "status", "projection_json", "projection_revision",
                             "settlement_json", "created_at", "updated_at"]},
            ],
            "operations": op_list(ops, "trashOperations"),
            "verification": op_str(ops, "trashSnapshot"),
        }),
        json!({
            "name": "conversations",
            "tables": [{
                "name": "storage_conversations",
                "keys": ["id", "user_id"],
                "columns": [
                    "id", "user_id", "title", "created_at_ms",
                    "updated_at_ms", "settings_json", "rev",
                ],
            }],
            "operations": conv_ops,
            "verification": op_str(ops, "conversationSnapshot"),
        }),
        json!({
            "name": "turn_tombstones",
            "tables": [{
                "name": "storage_turn_tombstones",
                "keys": ["conversation_id", "turn_id"],
                "columns": ["conversation_id", "turn_id", "user_id", "deleted_at"],
            }],
            "operations": tombstone_ops,
            "verification": "exact-owner-identity-deletion-clock;atomic-claim-delta-retention-indexes;independent-catalog",
        }),
        json!({
            "name": "attempts",
            "tables": [{
                "name": "storage_generation_attempts", "keys": ["attempt_id"],
                "columns": ["attempt_id", "conversation_id", "turn_id", "command_id",
                            "task_id", "operation", "dispatch_mode", "queue_id", "queue_state",
                            "status", "base_projection_revision", "resume_anchor_json",
                            "config_json", "error_json", "timing_trace_json", "created_at",
                            "started_at", "settled_at", "superseded_at"],
            }],
            "operations": op_list(ops, "attemptOperations"),
            "verification": op_str(ops, "attemptSnapshot"),
        }),
        json!({
            "name": "attempt_events",
            "tables": [{
                "name": "storage_attempt_events", "keys": ["attempt_id", "sequence"],
                "columns": ["attempt_id", "sequence", "conversation_id", "turn_id",
                            "projection_revision", "type", "payload_json", "payload_bytes", "created_at"],
            }],
            "operations": attempt_event_ops,
            "verification": op_str(ops, "attemptEventSnapshot"),
        }),
        json!({
            "name": "command_receipts_v2",
            "tables": [{
                "name": "storage_command_receipts_v2", "keys": ["command_key"],
                "columns": ["command_key", "operation", "request_digest",
                            "response_json", "committed_at_ms"],
            }],
            "operations": receipt_v2_ops,
            "verification": op_str(ops, "commandReceiptSnapshot"),
        }),
        json!({
            "name": "command_receipts",
            "tables": [{
                "name": "storage_command_receipts", "keys": ["command_id"],
                "columns": ["command_id", "operation", "request_digest",
                            "response_json", "committed_at_ms"],
            }],
            "operations": legacy_receipt_ops,
            "verification": op_str(ops, "commandReceiptSnapshot"),
        }),
        json!({
            "name": "turns",
            "tables": [{
                "name": "storage_conversation_turns",
                "keys": ["turn_id"],
                "columns": [
                    "turn_id", "conversation_id", "user_id",
                    "presentation_id", "lane_id", "parent_turn_id",
                    "ordinal", "actor", "kind", "run_id", "status",
                    "current_attempt_id", "projection_json",
                    "projection_revision", "settlement_json",
                    "created_at", "updated_at",
                ],
            }],
            "operations": op_list(ops, "turnOperations"),
            "verification": op_str(ops, "turnSnapshot"),
        }),
        json!({
            "name": "storage_events",
            "tables": [{
                "name": "storage_events", "keys": ["task_id", "sequence"],
                "columns": ["task_id", "sequence", "event_json", "created_at_ms",
                            "stream_kind", "event_type", "event_kind", "owner_user_id",
                            "project_key", "project_sequence"],
            }],
            "operations": storage_event_ops,
            "verification": op_str(ops, "storageEventSnapshot"),
        }),
        json!({
            "name": "conversation_sync_events",
            "tables": [{
                "name": "storage_conversation_changes",
                "keys": ["conversation_id", "user_id", "sync_sequence"],
                "columns": ["conversation_id", "user_id", "sync_sequence",
                            "change_type", "turn_id", "attempt_id", "event_json",
                            "created_at", "attempt_sequence"],
            }],
            "operations": sync_event_ops,
            "verification": op_str(ops, "conversationSyncEventSnapshot"),
        }),
        json!({
            "name": "conversation_sync_heads",
            "tables": [{
                "name": "storage_conversation_sync_heads",
                "keys": ["conversation_id", "user_id"],
                "columns": ["conversation_id", "user_id", "sync_sequence", "updated_at"],
            }],
            "operations": op_list(ops, "conversationSyncHeadOperations"),
            "verification": op_str(ops, "conversationSyncHeadSnapshot"),
        }),
        json!({
            "name": "frozen_transcripts",
            "tables": [{
                "name": "storage_conversations", "keys": ["id", "user_id"],
                "columns": ["id", "user_id", "created_at_ms", "messages_json"],
            }],
            "operations": concat_ops(ops, &["frozenTranscriptOperations", "frozenTranscriptUploadOperations"]),
            "verification": "exact-public-message-pages-and-stored-source-sha256;complete-only-after-independent-page-catalog-and-content-verification",
        }),
        json!({
            "name": "raw_archives",
            "tables": [{
                "name": "storage_raw_archives", "keys": ["archive_id"],
                "columns": ["archive_id", "user_id", "conversation_id", "turn_id", "attempt_id",
                            "task_id", "round_num", "transport_attempt", "request_blob", "response_blob",
                            "request_bytes", "response_bytes", "stored_bytes", "request_sha256",
                            "response_sha256", "integrity", "truncation_reason", "summary_json", "created_at_ms"],
            }],
            "operations": op_list(ops, "rawArchiveOperations"),
            "verification": op_str(ops, "rawArchiveSnapshot"),
        }),
        json!({
            "name": "compaction_archives",
            "tables": [{
                "name": "storage_compaction_archives", "keys": ["archive_id"],
                "columns": ["archive_id", "archive_scope", "conversation_id", "user_id",
                            "messages_json", "post_messages_json", "summary", "receipt_json",
                            "trigger", "task_id", "round_num", "model", "tokens_before",
                            "tokens_after", "msgs_before", "msgs_after", "reason",
                            "payload_size", "created_at_ms"],
            }],
            "operations": op_list(ops, "compactionArchiveOperations"),
            "verification": op_str(ops, "compactionArchiveSnapshot"),
        }),
        json!({
            "name": "credentials",
            "tables": [{
                "name": "auth_credentials",
                "keys": ["id"],
                "columns": [
                    "id", "owner_user_id", "account_user_id", "tenant_id",
                    "name", "prefix", "secret_hash", "scopes",
                    "rate_limit_rpm", "rate_limit_tpd", "created_at",
                    "last_used_at", "expires_at", "disabled", "revoked_at",
                    "metadata",
                ],
            }],
            "operations": [
                "credential.create", "credential.update", "credential.touch",
                "credential.revoke", "credential.list", "credential.identify",
            ],
        }),
        json!({
            "name": "providers",
            "tables": [{
                "name": "byo_providers",
                "keys": ["id"],
                "columns": [
                    "id", "owner_user_id", "tenant_id", "name", "base_url",
                    "api_key_ciphertext", "key_hint", "models_json",
                    "extra_headers_json", "thinking_format", "disabled",
                    "created_at", "updated_at", "last_used_at",
                ],
            }],
            "operations": [
                "provider.create", "provider.update", "provider.touch",
                "provider.list", "provider.get",
            ],
            "verification": "independent-get-and-list;list-redacts-ciphertext",
        }),
        json!({
            "name": "billing",
            "tables": [
                {
                    "name": "billing_wallets",
                    "keys": ["user_id"],
                    "columns": [
                        "user_id", "balance_micro", "currency",
                        "low_balance_alert_micro", "updated_at",
                    ],
                },
                {
                    "name": "billing_ledger",
                    "keys": ["id"],
                    "columns": [
                        "id", "user_id", "ts", "amount_micro", "kind",
                        "ref_type", "ref_id", "balance_after_micro", "note",
                    ],
                },
            ],
            "operations": op_list(ops, "billingOperations"),
            "verification": op_str(ops, "billingSnapshot"),
        }),
        json!({
            "name": "task_results",
            "tables": [{
                "name": "storage_records",
                "keys": ["namespace", "record_key"],
                "columns": [
                    "namespace", "record_key", "value_json", "version",
                    "updated_at_ms",
                ],
            }],
            "operations": op_list(ops, "taskResultOperations"),
            "verification": op_str(ops, "taskResultSnapshot"),
            "sourceNamespace": "task_results",
        }),
        json!({
            "name": "continuation",
            "tables": [{
                "name": "storage_records",
                "keys": ["namespace", "record_key"],
                "columns": [
                    "namespace", "record_key", "value_json", "version",
                    "updated_at_ms",
                ],
            }],
            "operations": op_list(ops, "continuationOperations"),
            "verification": op_str(ops, "continuationSnapshot"),
            "sourceNamespace": "model.continuation.v1",
        }),
        json!({
            "name": "records",
            "tables": [{
                "name": "storage_records",
                "keys": ["namespace", "record_key"],
                "columns": [
                    "namespace", "record_key", "value_json", "version",
                    "updated_at_ms",
                ],
            }],
            "operations": op_list(ops, "recordOperations"),
            "verification": "sha256-chain-v1;exact-json-version-timestamp;independent-owner-catalog",
            "excludedNamespaces": op_list(ops, "excludedRecordNamespaces"),
            "excludedPrefixes": op_list(ops, "excludedRecordPrefixes"),
        }),
        json!({
            "name": "paper_build_budget",
            "tables": [{
                "name": "storage_records",
                "keys": ["namespace", "record_key"],
                "columns": [
                    "namespace", "record_key", "value_json", "version",
                    "updated_at_ms",
                ],
            }],
            "operations": op_list(ops, "paperBuildBudgetOperations"),
            "verification": op_str(ops, "paperBuildBudgetSnapshot"),
            "sourceNamespace": "paper.build.budget.v1",
        }),
        json!({
            "name": "paper_document_budget",
            "tables": [{
                "name": "storage_records",
                "keys": ["namespace", "record_key"],
                "columns": [
                    "namespace", "record_key", "value_json", "version",
                    "updated_at_ms",
                ],
            }],
            "operations": op_list(ops, "paperDocumentBudgetOperations"),
            "verification": op_str(ops, "paperDocumentBudgetSnapshot"),
            "sourceNamespace": "paper.document.budget.v1",
        }),
        json!({
            "name": "desktop_egress",
            "tables": [{
                "name": "storage_desktop_egress_preferences",
                "keys": ["owner_user_id"],
                "columns": ["owner_user_id", "agent_id", "updated_at_ms"],
            }],
            "operations": op_list(ops, "desktopEgressOperations"),
            "verification": op_str(ops, "desktopEgressSnapshot"),
        }),
        json!({
            "name": "daily_cost",
            "tables": [{
                "name": "daily_cost_cache",
                "keys": ["user_id", "date"],
                "columns": ["user_id", "date", "cost", "conversations_json",
                            "computed_at"],
            }],
            "operations": op_list(ops, "dailyCostOperations"),
            "verification": op_str(ops, "dailyCostSnapshot"),
        }),
        json!({
            "name": "rate_limit_events",
            "tables": [{
                "name": "storage_rate_limit_events",
                "keys": ["event_id"],
                "columns": ["event_id", "endpoint", "client_key",
                            "occurred_at_ms", "expires_at_ms"],
            }],
            "operations": op_list(ops, "rateLimitEventOperations"),
            "verification": op_str(ops, "rateLimitEventSnapshot"),
        }),
        json!({
            "name": "orchestration",
            "tables": [
                {
                    "name": "orchestration_definitions",
                    "keys": ["id"],
                    "columns": ["id", "user_id", "tenant_id", "name",
                                "definition_json", "created_at_ms",
                                "updated_at_ms"],
                },
                {
                    "name": "orchestration_runs",
                    "keys": ["id"],
                    "columns": ["id", "user_id", "tenant_id", "orch_id", "name",
                                "definition", "input", "status", "final",
                                "error", "created_by", "created_at",
                                "updated_at", "finished_at"],
                    "optionalColumns": ["continuity_pending"],
                },
                {
                    "name": "orchestration_run_events",
                    "keys": ["run_id", "user_id", "tenant_id", "seq"],
                    "columns": ["run_id", "user_id", "tenant_id", "seq", "type",
                                "node_id", "payload", "ts"],
                },
            ],
            "operations": concat_ops(ops, &["orchestrationDefinitionOperations", "orchestrationRunOperations", "orchestrationEventOperations"]),
            "verification": join_snaps(ops, &["orchestrationDefinitionSnapshot", "orchestrationRunSnapshot", "orchestrationEventSnapshot"]),
        }),
        json!({
            "name": "swarm",
            "tables": [
                {
                    "name": "swarm_sessions",
                    "keys": ["swarm_key"],
                    "columns": ["swarm_key", "conv_id", "task_id", "status",
                                "specs_json", "config_json", "created_at",
                                "updated_at"],
                },
                {
                    "name": "swarm_agents",
                    "keys": ["swarm_key", "agent_id"],
                    "columns": ["swarm_key", "agent_id", "role", "objective",
                                "status", "messages_json", "result_json",
                                "rounds_used", "delivered", "updated_at"],
                },
                {
                    "name": "swarm_agent_checkpoint_markers",
                    "keys": ["swarm_key", "agent_id"],
                    "columns": ["swarm_key", "agent_id", "result_json",
                                "rounds_used", "updated_at"],
                },
                {
                    "name": "swarm_run_lifecycle",
                    "keys": ["run_identity"],
                    "columns": ["run_identity", "swarm_key", "owner_id",
                                "receipt_json"],
                },
            ],
            "operations": concat_ops(ops, &["swarmSessionOperations", "swarmAgentOperations"]),
            "verification": join_snaps(ops, &["swarmSessionSnapshot", "swarmAgentSnapshot"]),
        }),
        json!({
            "name": "integration",
            "tables": [
                {
                    "name": "integration_workspaces",
                    "keys": ["id"],
                    "columns": ["id", "user_id", "project_root", "task_id",
                                "title", "workspace_path", "managed", "state",
                                "base_sha", "checkpoint_sha", "candidate_sha",
                                "error", "created_at", "updated_at"],
                },
                {
                    "name": "integration_events",
                    "keys": ["id"],
                    "columns": ["id", "user_id", "project_root", "task_id",
                                "kind", "message", "detail", "created_at"],
                },
                {
                    "name": "integration_workspace_meta",
                    "keys": ["user_id", "project_root", "task_id"],
                    "columns": ["user_id", "project_root", "task_id",
                                "origin_json", "updated_at"],
                },
            ],
            "operations": concat_ops(ops, &["integrationWorkspaceOperations", "integrationEventOperations", "integrationMetaOperations"]),
            "verification": join_snaps(ops, &["integrationWorkspaceSnapshot", "integrationEventSnapshot", "integrationMetaSnapshot"]),
        }),
        json!({
            "name": "paper",
            "tables": [
                {
                    "name": "paper_library",
                    "keys": ["id", "user_id"],
                    "columns": ["id", "user_id", "title", "pdf_url",
                                "pdf_filename", "arxiv_id", "paper_hash",
                                "parsed_text", "parser_version", "qa_history",
                                "images", "babel_cache", "page_count",
                                "folder_id", "created_at", "updated_at"],
                },
                {
                    "name": "paper_reports",
                    "keys": ["user_id", "paper_hash", "lang"],
                    "columns": ["user_id", "paper_hash", "lang", "report",
                                "model", "meta", "created_at"],
                },
                {
                    "name": "paper_translations",
                    "keys": ["user_id", "paper_hash", "lang"],
                    "columns": ["user_id", "paper_hash", "lang", "text",
                                "model", "created_at"],
                },
                {
                    "name": "paper_notes",
                    "keys": ["user_id", "id"],
                    "columns": ["user_id", "id", "paper_hash", "lang",
                                "anchor", "note", "created_at", "updated_at"],
                },
                {
                    "name": "paper_podcasts",
                    "keys": ["user_id", "paper_hash", "mode", "lang", "voice"],
                    "columns": ["user_id", "paper_hash", "mode", "lang",
                                "voice", "status", "script_json", "file_path",
                                "duration_sec", "model", "tts_model", "meta",
                                "created_at", "updated_at"],
                },
            ],
            "operations": concat_ops(ops, &["paperLibraryOperations", "paperReportOperations", "paperTranslationOperations", "paperNoteOperations", "paperPodcastOperations"]),
            "verification": join_snaps(ops, &["paperLibrarySnapshot", "paperReportSnapshot", "paperTranslationSnapshot", "paperNoteSnapshot", "paperPodcastSnapshot"]),
        }),
        json!({
            "name": "knowledge",
            "tables": [
                {
                    "name": "storage_knowledge_documents",
                    "keys": ["user_id", "id"],
                    "columns": ["user_id", "id", "sha256", "name",
                                "stored_name", "kind", "size_bytes", "method",
                                "warnings_json", "text_chars", "chunk_count",
                                "pages", "scope", "media_metadata_json",
                                "created_at", "updated_at"],
                },
                {
                    "name": "storage_knowledge_chunks",
                    "keys": ["user_id", "document_id", "ordinal"],
                    "columns": ["user_id", "document_id", "ordinal",
                                "section", "location", "content",
                                "search_text"],
                },
                {
                    "name": "storage_knowledge_assets",
                    "keys": ["user_id", "id"],
                    "columns": ["user_id", "id", "document_id", "ordinal",
                                "kind", "stored_name", "mime_type", "sha256",
                                "size_bytes", "width", "height", "page",
                                "pages_json", "bbox_json", "caption",
                                "ocr_text", "description", "enrichment_status",
                                "enrichment_model", "enrichment_error",
                                "metadata_json", "created_at", "updated_at"],
                },
                {
                    "name": "storage_knowledge_chunk_assets",
                    "keys": ["user_id", "document_id", "chunk_ordinal",
                             "asset_id", "relation"],
                    "columns": ["user_id", "document_id", "chunk_ordinal",
                                "asset_id", "relation", "ordinal"],
                },
                {
                    "name": "storage_knowledge_terms",
                    "keys": ["user_id", "term", "document_id",
                             "chunk_ordinal"],
                    "columns": ["user_id", "term", "document_id",
                                "chunk_ordinal"],
                },
                {
                    "name": "storage_knowledge_settings",
                    "keys": ["user_id"],
                    "columns": ["user_id", "enabled", "visual_enrichment",
                                "updated_at"],
                },
            ],
            "operations": op_list(ops, "knowledgeOperations"),
            "verification": op_str(ops, "knowledgeSnapshot"),
        }),
        json!({
            "name": "chat_artifacts",
            "tables": [{
                "name": "chat_artifacts",
                "keys": ["id"],
                "columns": [
                    "id", "conv_id", "task_id", "msg_id", "source",
                    "source_ref", "format", "title", "content",
                    "content_sha256", "size_bytes", "version", "parent_id",
                    "pinned", "meta", "created_at", "deleted_at",
                ],
            }],
            "operations": op_list(ops, "chatArtifactOperations"),
            "verification": op_str(ops, "chatArtifactSnapshot"),
        }),
        json!({
            "name": "tool_result_artifacts",
            "tables": [{
                "name": "tool_result_artifacts",
                "keys": ["user_id", "content_sha256"],
                "columns": [
                    "user_id", "content_sha256", "content", "media_type",
                    "size_bytes", "created_at_ms", "expires_at_ms",
                    "last_accessed_at_ms",
                ],
            }],
            "operations": op_list(ops, "toolResultOperations"),
            "verification": op_str(ops, "toolResultSnapshot"),
        }),
        json!({
            "name": "browser_observations",
            "tables": [
                {
                    "name": "storage_browser_site_observations",
                    "keys": ["owner_user_id", "origin", "route_family", "operation"],
                    "columns": [
                        "owner_user_id", "origin", "route_family", "operation",
                        "schema_version", "strategy", "hints_json",
                        "anti_bot_vendor", "auth_signal", "status",
                        "confidence_milli", "visit_count", "successful_visits",
                        "hinted_visits", "hint_match_visits",
                        "consecutive_failures", "last_outcome",
                        "last_elapsed_ms", "last_verified_at_ms",
                        "last_observed_at_ms", "expires_at_ms", "payload_bytes",
                    ],
                },
                {
                    "name": "storage_browser_site_observation_owners",
                    "keys": ["owner_user_id"],
                    "columns": ["owner_user_id", "touched_at_ms"],
                },
            ],
            "operations": op_list(ops, "browserObservationOperations"),
            "verification": op_str(ops, "browserObservationSnapshot"),
        }),
        json!({
            "name": "model_routing",
            "tables": [
                {
                    "name": "storage_model_routing_authorities",
                    "keys": ["owner_user_id", "tenant_id"],
                    "columns": [
                        "owner_user_id", "tenant_id", "revision",
                        "document_json", "backup_json",
                        "migration_receipt_json", "updated_at",
                    ],
                },
                {
                    "name": "storage_model_routing_secrets",
                    "keys": ["owner_user_id", "tenant_id", "secret_reference"],
                    "columns": [
                        "owner_user_id", "tenant_id", "secret_reference",
                        "ciphertext", "key_hint", "created_at", "updated_at",
                    ],
                },
            ],
            "operations": concat_ops(ops, &["modelRoutingAuthorityOperations", "modelRoutingSecretOperations"]),
            "verification": op_str(ops, "modelRoutingAuthoritySnapshot"),
        }),
        json!({
            "name": "plugin_store",
            "tables": [
                {
                    "name": "storage_plugin_manifests",
                    "keys": ["namespace"],
                    "columns": ["namespace", "manifest_version", "manifest_json",
                                "updated_at_ms"],
                },
                {
                    "name": "storage_plugin_rows",
                    "keys": ["namespace", "table_name", "row_key"],
                    "columns": ["namespace", "table_name", "row_key",
                                "document_json", "version", "updated_at_ms"],
                },
                {
                    "name": "storage_plugin_unique_values",
                    "keys": ["namespace", "table_name", "index_name", "index_value"],
                    "columns": ["namespace", "table_name", "index_name",
                                "index_value", "row_key"],
                },
            ],
            "operations": concat_ops(ops, &["pluginManifestOperations", "pluginRowsOperations", "pluginUniqueOperations"]),
            "verification": op_str(ops, "pluginManifestSnapshot"),
        }),
        json!({
            "name": "project_brain_legacy_cutover",
            "tables": [],
            "operations": op_list(ops, "projectBrainOperations"),
            "verification": format!("exact-native-cutover-fold;owner-scoped-catalog;{}", op_str(ops, "projectBrainSnapshot")),
        }),
        json!({
            "name": "project_brain_projects",
            "tables": [{
                "name": "storage_project_brain_projects",
                "keys": ["owner_user_id", "project_key"],
                "columns": ["owner_user_id", "project_key", "head_sequence",
                            "checkpoint_sequence", "projection_json",
                            "updated_at_ms"],
            }],
            "operations": op_list(ops, "projectBrainOperations"),
            "verification": op_str(ops, "projectBrainSnapshot"),
        }),
        json!({
            "name": "optimizer",
            "tables": [
                {
                    "name": "optimizer_proposals",
                    "keys": ["user_id", "id"],
                    "columns": [
                        "user_id", "id", "created_at", "title", "rationale",
                        "action_type", "action_args", "severity", "confidence",
                        "evidence", "status", "status_reason",
                    ],
                },
                {
                    "name": "optimizer_action_log",
                    "keys": ["user_id", "id"],
                    "columns": [
                        "user_id", "id", "proposal_id", "applied_at",
                        "expires_at", "pre_metric", "outcome_metric",
                        "outcome_recorded_at", "reverted_at", "revert_reason",
                    ],
                },
            ],
            "operations": op_list(ops, "optimizerOperations"),
            "verification": op_str(ops, "optimizerSnapshot"),
        }),
        json!({
            "name": "log_aggregates",
            "tables": [{
                "name": "log_aggregates",
                "keys": ["fingerprint"],
                "columns": ["fingerprint", "level", "logger", "template",
                            "sample", "count", "first_seen", "last_seen"],
            }],
            "operations": op_list(ops, "logAggregateOperations"),
            "verification": op_str(ops, "logAggregateSnapshot"),
        }),
        json!({
            "name": "billing_payments",
            "tables": [{
                "name": "billing_payments",
                "keys": ["id"],
                "columns": ["id", "user_id", "provider", "provider_id",
                            "amount_minor", "currency", "credit_micro",
                            "status", "created_at", "settled_at", "raw"],
            }],
            "operations": op_list(ops, "billingPaymentOperations"),
            "verification": op_str(ops, "billingPaymentSnapshot"),
        }),
        json!({
            "name": "billing_redeem_codes",
            "tables": [{
                "name": "billing_redeem_codes",
                "keys": ["code"],
                "columns": ["code", "amount_micro", "batch", "created_by",
                            "created_at", "expires_at", "redeemed_by",
                            "redeemed_at", "note"],
            }],
            "operations": op_list(ops, "billingRedeemOperations"),
            "verification": op_str(ops, "billingRedeemSnapshot"),
        }),
        json!({
            "name": "queue_items",
            "tables": [{
                "name": "storage_queue_items",
                "keys": ["id"],
                "columns": ["id", "user_id", "conv_id", "payload_json",
                            "config_json", "position", "kind", "priority",
                            "created_at_ms", "leased_until_ms",
                            "lease_task_id", "input_turn_id",
                            "output_turn_id", "attempt_id"],
            }],
            "operations": op_list(ops, "queueItemOperations"),
            "verification": op_str(ops, "queueItemSnapshot"),
        }),
        json!({
            "name": "autopilot_markers",
            "tables": [{
                "name": "storage_autopilot_markers",
                "keys": ["conv_id"],
                "columns": ["conv_id", "user_id", "queue_id", "config_json",
                            "created_at_ms"],
            }],
            "operations": op_list(ops, "queueAutopilotMarkerOperations"),
            "verification": op_str(ops, "queueAutopilotMarkerSnapshot"),
        }),
        json!({
            "name": "timers",
            "tables": [
                {
                    "name": "storage_timers",
                    "keys": ["id"],
                    "columns": ["id", "user_id", "conv_id", "source_task_id",
                                "check_instruction", "check_command",
                                "continuation_message", "poll_interval",
                                "max_polls", "poll_count", "status",
                                "tools_config", "created_at", "updated_at",
                                "triggered_at", "cancelled_at",
                                "execution_task_id", "last_poll_at",
                                "last_poll_decision", "last_poll_reason",
                                "condition_kind", "condition_command",
                                "condition_regex", "promotion_streak",
                                "fallback_streak", "promoted_at", "origin"],
                },
                {
                    "name": "storage_timer_poll_log",
                    "keys": ["id"],
                    "columns": ["id", "timer_id", "poll_time", "decision",
                                "reason", "check_output", "tokens_used",
                                "model", "poll_id", "raw_output", "tier",
                                "predicate_matched", "llm_agreed"],
                },
            ],
            "operations": concat_ops(ops, &["timerOperations", "timerPollOperations"]),
            "verification": join_snaps(ops, &["timerSnapshot", "timerPollSnapshot"]),
        }),
        json!({
            "name": "scheduled_tasks",
            "tables": [
                {
                    "name": "storage_scheduled_tasks",
                    "keys": ["id"],
                    "columns": ["id", "user_id", "system_key", "name",
                                "schedule", "task_type", "command",
                                "description", "enabled", "notify_on_failure",
                                "notify_on_success", "max_runtime", "last_run",
                                "last_result", "last_status", "run_count",
                                "fail_count", "created_at", "updated_at",
                                "target_conv_id", "source_conv_id",
                                "tools_config", "poll_count", "last_poll_at",
                                "last_poll_decision", "last_poll_reason",
                                "last_execution_at", "last_execution_task_id",
                                "last_execution_status", "execution_count",
                                "max_executions", "expires_at",
                                "condition_kind", "condition_command",
                                "condition_regex", "promotion_streak",
                                "fallback_streak", "promoted_at"],
                },
                {
                    "name": "storage_proactive_poll_log",
                    "keys": ["id"],
                    "columns": ["id", "task_id", "poll_time", "decision",
                                "reason", "status_snapshot", "model",
                                "tokens_used", "execution_task_id", "tier",
                                "predicate_matched", "llm_agreed"],
                },
            ],
            "operations": concat_ops(ops, &["schedulerTaskOperations", "schedulerPollOperations"]),
            "verification": join_snaps(ops, &["schedulerTaskSnapshot", "schedulerPollSnapshot"]),
        }),
        json!({
            "name": "worker_jobs",
            "tables": [{
                "name": "storage_worker_jobs",
                "optionalColumns": ["lease_authority_epoch", "wake_sequence"],
                "keys": ["task_id"],
                "columns": ["task_id", "user_id", "tenant_id", "task_kind",
                            "payload_json", "idempotency_key",
                            "request_digest", "status", "priority",
                            "available_at_ms", "claim_owner",
                            "lease_deadline_ms", "fencing_token", "attempt_no",
                            "heartbeat_at_ms", "cancel_sequence",
                            "cancel_requested_at_ms", "cancel_reason",
                            "replay_cursor", "result_ref", "error_json",
                            "created_at_ms", "updated_at_ms",
                            "terminal_at_ms"],
            }],
            "operations": op_list(ops, "workerJobOperations"),
            "verification": op_str(ops, "workerJobSnapshot"),
        }),
    ];

    let record_ops = Value::Array(op_list(ops, "recordOperations"));
    if let Value::Array(ret_tables) = retired_tables_json() {
        for table in ret_tables {
            let tname = table.get("name").and_then(Value::as_str).unwrap_or("");
            domains.push(json!({
                "name": format!("retired.{tname}"),
                "tables": [table],
                "operations": record_ops,
                "verification": "typed-all-column-archive;exact-row-identity;independent-catalog",
            }));
        }
    }
    if let Value::Array(large_tables) = retired_large_tables_json() {
        for table in large_tables {
            let tname = table.get("name").and_then(Value::as_str).unwrap_or("");
            domains.push(json!({
                "name": format!("retired_large.{tname}"),
                "tables": [table],
                "operations": record_ops,
                "verification": "typed-raw-cell-bytes;parts-before-row-manifest;independent-part-and-row-catalogs",
            }));
        }
    }

    let mut retired_large_policy = Map::new();
    retired_large_policy.insert("namespace".into(), Value::String(retired_large_ns.into()));
    if retired_large_limits.is_empty() {
        retired_large_policy.insert("maximumSourceRows".into(), json!(65_536));
        retired_large_policy.insert("maximumRowBytes".into(), json!(67_108_864));
        retired_large_policy.insert("maximumEncodedBytes".into(), json!(68_719_476_736_i64));
        retired_large_policy.insert("maximumTargetRecords".into(), json!(1_048_576));
        retired_large_policy.insert("inlineCellBytes".into(), json!(1024));
        retired_large_policy.insert("maximumRootBytes".into(), json!(1_048_576));
        retired_large_policy.insert(
            "publication".into(),
            json!("parts-before-row-manifest;verified-prefix-before-checkpoint;inactive-user-history;no-automatic-expiry"),
        );
    } else {
        for (k, v) in retired_large_limits {
            retired_large_policy.insert(k, v);
        }
    }

    let plan = json!({
        "id": "tofu-db.offline-import.v29",
        "retiredSearchRebuildPolicy": "fts5-internal-index-with-archived-content-and-config",
        "retiredTradingMirrorPolicy": "exact-current-plugin-rows",
        "turnProjectionSourcePolicy": "decode-private-storage-codec;require-materialized-inline-projection;reject-checkpoints-and-patch-heads",
        "domains": domains,
        "sourceMetadataPolicy": metadata_policy_json(),
        "legacyProjectBrainCutoverPolicy": legacy_pb_policy,
        "retiredArchivePolicy": {
            "namespace": retired_ns,
            "maximumRows": retired_max_rows,
            "maximumBytes": retired_max_bytes,
            "maximumEncodedDocumentBytes": 2 * 1024 * 1024,
            "semantics": "inactive-typed-rows;explicit-operator-custody;no-live-state-replay",
        },
        "retiredLargeArchivePolicy": Value::Object(retired_large_policy),
    });

    let canonical = canonical_json_ascii(&plan)?;
    let plan_sha256 = sha256_hex(canonical.as_bytes());
    Ok(json!({
        "plan": plan,
        "plan_sha256": plan_sha256,
        "legacy_project_brain_cutover_policy": legacy_pb_policy,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_source_table_inventory_matches_the_maintained_plan() {
        let saved: Value = serde_json::from_str(include_str!(
            "../../../../contracts/generated_sqlite_import_plan_inventory_v1.json"
        )).unwrap();
        let plan = build_plan(&json!({"operator_session": {}})).unwrap();
        let plan = &plan["plan"];
        let domains: Vec<Value> = plan["domains"].as_array().unwrap().iter().map(|domain| {
            let tables: Vec<&Value> = domain["tables"].as_array().unwrap().iter()
                .map(|table| &table["name"]).collect();
            json!({"name": domain["name"], "tables": tables})
        }).collect();
        assert_eq!(saved["planId"], plan["id"]);
        assert_eq!(saved["domains"], json!(domains));
    }
}
