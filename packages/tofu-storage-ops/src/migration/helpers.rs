//! Pure-Rust migration support modules:
//! - checkpoint binding, envelope verification, entry validation & monotonic transitions
//! - source metadata policy & validation
//! - retired & retired_large table specs, key/document/root/part builders & catalog validators
//! - project_brain legacy watch fold & projection synthesizer
//! - retired FTS5 search layout verifier
//! - retired transport & reconstructible projection / event-read-guard verifier
//! - trading mirrors manifest & multiset SHA-256 verifier
//! - source table coverage verdict
//! - offline_maintenance SQL builders (retention queries & portable archive DDL)

use std::collections::{BTreeMap, HashMap, HashSet};

use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::codecs::{canonical_json_ascii, canonical_json_utf8, sha256_bytes, sha256_hex};
use crate::rpc::{RpcError, RpcResult};

fn ckpt_err(msg: impl Into<String>) -> RpcError {
    RpcError::new("MigrationCheckpointError", msg)
}

fn import_err(msg: impl Into<String>) -> RpcError {
    RpcError::new("MigrationImportError", msg)
}

fn is_hex64(value: &Value) -> bool {
    let Some(s) = value.as_str() else {
        return false;
    };
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_count(value: &Value) -> bool {
    value.as_i64().is_some_and(|n| n >= 0)
}

fn is_valid_cursor(
    value: &Value,
    max_key_columns: usize,
    max_cursor_bytes: usize,
) -> RpcResult<bool> {
    let Some(items) = value.as_array() else {
        return Ok(false);
    };
    if items.len() > max_key_columns {
        return Ok(false);
    }
    let mut est_len = 0usize;
    for part in items {
        if let Some(s) = part.as_str() {
            est_len += s.len();
        } else if part.as_i64().is_some() {
            est_len += 20;
        } else {
            return Ok(false);
        }
    }
    if est_len > max_cursor_bytes {
        return Ok(false);
    }
    let canonical = canonical_json_ascii(value)
        .map_err(|_| ckpt_err("migration state is not canonical JSON"))?;
    Ok(canonical.len() <= max_cursor_bytes)
}

fn validate_domain_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > 128 {
        return false;
    }
    if !bytes[0].is_ascii_lowercase() {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'.' | b'-'))
}

fn validate_checkpoint_entry(
    domain: &str,
    entry: &Value,
    max_key_columns: usize,
    max_cursor_bytes: usize,
) -> RpcResult<()> {
    let Some(obj) = entry.as_object() else {
        return Err(ckpt_err("invalid migration domain progress"));
    };
    if !validate_domain_name(domain)
        || obj.len() != 4
        || !obj.contains_key("cursor")
        || !obj.contains_key("rows")
        || !obj.contains_key("sha256")
        || !obj.contains_key("complete")
    {
        return Err(ckpt_err("invalid migration domain progress"));
    }
    let cursor = &obj["cursor"];
    let rows = &obj["rows"];
    let sha = &obj["sha256"];
    let Some(complete) = obj["complete"].as_bool() else {
        return Err(ckpt_err("invalid migration domain progress"));
    };
    if !is_valid_cursor(cursor, max_key_columns, max_cursor_bytes)?
        || !is_count(rows)
        || !is_hex64(sha)
    {
        return Err(ckpt_err("invalid migration domain progress"));
    }
    let cursor_empty = cursor.as_array().is_some_and(Vec::is_empty);
    let rows_zero = rows.as_i64() == Some(0);
    if complete && !cursor_empty {
        return Err(ckpt_err("invalid migration domain progress"));
    }
    if !complete && (rows_zero != cursor_empty) {
        return Err(ckpt_err("invalid migration domain progress"));
    }
    Ok(())
}

// ── Checkpoint ops ───────────────────────────────────────────────────────────

fn op_checkpoint_validate_binding(payload: &Value) -> RpcResult<Value> {
    let target_uuid = payload
        .get("target_authority_uuid")
        .and_then(Value::as_str)
        .unwrap_or("");
    if target_uuid.len() != 36 {
        return Err(ckpt_err("invalid target authority identity"));
    }
    let parsed =
        Uuid::parse_str(target_uuid).map_err(|_| ckpt_err("invalid target authority identity"))?;
    let canonical_uuid = parsed.hyphenated().to_string();
    let source_sha = payload.get("source_sha256").unwrap_or(&Value::Null);
    let plan_sha = payload.get("plan_sha256").unwrap_or(&Value::Null);
    let schema_ver = payload.get("source_schema_version").unwrap_or(&Value::Null);
    if !is_hex64(source_sha)
        || !is_hex64(plan_sha)
        || !is_count(schema_ver)
        || schema_ver.as_i64() == Some(0)
        || canonical_uuid != target_uuid
        || parsed.is_nil()
    {
        return Err(ckpt_err("invalid migration binding"));
    }
    Ok(json!({
        "sourceSha256": source_sha,
        "sourceSchemaVersion": schema_ver,
        "targetAuthorityUuid": target_uuid,
        "planSha256": plan_sha,
    }))
}

fn op_checkpoint_validate_envelope(payload: &Value) -> RpcResult<Value> {
    let envelope = payload.get("envelope").unwrap_or(&Value::Null);
    let binding = payload.get("binding").unwrap_or(&Value::Null);
    let fmt = payload.get("format").and_then(Value::as_str).unwrap_or("");
    let max_domains = payload
        .get("max_domains")
        .and_then(Value::as_u64)
        .unwrap_or(256) as usize;
    let max_key_columns = payload
        .get("max_key_columns")
        .and_then(Value::as_u64)
        .unwrap_or(16) as usize;
    let max_cursor_bytes = payload
        .get("max_cursor_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(8192) as usize;

    let Some(env_obj) = envelope.as_object() else {
        return Err(ckpt_err("checkpoint envelope is invalid"));
    };
    if env_obj.len() != 2 || !env_obj.contains_key("body") || !env_obj.contains_key("sha256") {
        return Err(ckpt_err("checkpoint envelope is invalid"));
    }
    let body = &env_obj["body"];
    let expected_sha = &env_obj["sha256"];
    let canonical_body = canonical_json_ascii(body)
        .map_err(|_| ckpt_err("migration state is not canonical JSON"))?;
    let actual_sha = sha256_hex(canonical_body.as_bytes());
    let Some(body_obj) = body.as_object() else {
        return Err(ckpt_err(
            "checkpoint checksum or source/target/plan binding differs",
        ));
    };
    if !is_hex64(expected_sha)
        || expected_sha.as_str() != Some(actual_sha.as_str())
        || body_obj.len() != 3
        || !body_obj.contains_key("format")
        || !body_obj.contains_key("binding")
        || !body_obj.contains_key("domains")
        || body_obj["format"].as_str() != Some(fmt)
        || &body_obj["binding"] != binding
    {
        return Err(ckpt_err(
            "checkpoint checksum or source/target/plan binding differs",
        ));
    }
    let Some(domains) = body_obj["domains"].as_object() else {
        return Err(ckpt_err("checkpoint domain bound exceeded"));
    };
    if domains.len() > max_domains {
        return Err(ckpt_err("checkpoint domain bound exceeded"));
    }
    for (domain, entry) in domains {
        validate_checkpoint_entry(domain, entry, max_key_columns, max_cursor_bytes)?;
    }
    Ok(Value::Object(domains.clone()))
}

fn op_checkpoint_plan_publish(payload: &Value) -> RpcResult<Value> {
    let domains = payload
        .get("domains")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let binding = payload.get("binding").cloned().unwrap_or(Value::Null);
    let fmt = payload.get("format").and_then(Value::as_str).unwrap_or("");
    let max_checkpoint_bytes = payload
        .get("max_checkpoint_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(2 * 1024 * 1024) as usize;
    let body = json!({
        "format": fmt,
        "binding": binding,
        "domains": domains,
    });
    let canonical_body = canonical_json_ascii(&body)
        .map_err(|_| ckpt_err("migration state is not canonical JSON"))?;
    let envelope = json!({
        "body": body,
        "sha256": sha256_hex(canonical_body.as_bytes()),
    });
    let canonical_env = canonical_json_ascii(&envelope)
        .map_err(|_| ckpt_err("migration state is not canonical JSON"))?;
    if canonical_env.len() + 1 > max_checkpoint_bytes {
        return Err(ckpt_err("checkpoint exceeds its aggregate byte bound"));
    }
    Ok(envelope)
}

fn op_checkpoint_record_prefix(payload: &Value) -> RpcResult<Value> {
    let domain = payload.get("domain").and_then(Value::as_str).unwrap_or("");
    let cursor = payload.get("cursor").unwrap_or(&Value::Null);
    let source_rows = payload.get("source_rows").unwrap_or(&Value::Null);
    let source_sha256 = payload.get("source_sha256").unwrap_or(&Value::Null);
    let target_rows = payload.get("target_rows").unwrap_or(&Value::Null);
    let target_sha256 = payload.get("target_sha256").unwrap_or(&Value::Null);
    let complete = payload
        .get("complete")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let max_domains = payload
        .get("max_domains")
        .and_then(Value::as_u64)
        .unwrap_or(256) as usize;
    let max_key_columns = payload
        .get("max_key_columns")
        .and_then(Value::as_u64)
        .unwrap_or(16) as usize;
    let max_cursor_bytes = payload
        .get("max_cursor_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(8192) as usize;
    let max_checkpoint_bytes = payload
        .get("max_checkpoint_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(2 * 1024 * 1024) as usize;

    if !is_valid_cursor(cursor, max_key_columns, max_cursor_bytes)? {
        return Err(ckpt_err("invalid migration resume cursor"));
    }
    let entry_cursor = if complete { json!([]) } else { cursor.clone() };
    let entry = json!({
        "cursor": entry_cursor,
        "rows": source_rows,
        "sha256": source_sha256,
        "complete": complete,
    });
    validate_checkpoint_entry(domain, &entry, max_key_columns, max_cursor_bytes)?;
    if !is_count(target_rows)
        || target_rows != source_rows
        || !is_hex64(target_sha256)
        || target_sha256 != source_sha256
    {
        return Err(ckpt_err("source and independently verified target differ"));
    }
    let mut domains = payload
        .get("domains")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if let Some(prior) = domains.get(domain) {
        if prior == &entry {
            return Ok(json!({"changed": false}));
        }
        let prior_complete = prior
            .get("complete")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let prior_rows = prior.get("rows").and_then(Value::as_i64).unwrap_or(0);
        let src_rows = source_rows.as_i64().unwrap_or(0);
        let prior_cursor = prior.get("cursor").unwrap_or(&Value::Null);
        let prior_sha = prior.get("sha256").unwrap_or(&Value::Null);
        if prior_complete
            || src_rows < prior_rows
            || (!complete && src_rows > prior_rows && cursor == prior_cursor)
            || (src_rows == prior_rows
                && ((!complete && cursor != prior_cursor) || source_sha256 != prior_sha))
        {
            return Err(ckpt_err(
                "migration progress regressed or changed a verified prefix",
            ));
        }
    }
    domains.insert(domain.to_owned(), entry);
    if domains.len() > max_domains {
        return Err(ckpt_err("checkpoint domain bound exceeded"));
    }
    let envelope = op_checkpoint_plan_publish(&json!({
        "domains": domains,
        "binding": payload.get("binding").cloned().unwrap_or(Value::Null),
        "format": payload.get("format").cloned().unwrap_or(Value::Null),
        "max_checkpoint_bytes": max_checkpoint_bytes,
    }))?;
    Ok(json!({
        "changed": true,
        "domains": domains,
        "envelope": envelope,
    }))
}

// ── Metadata policy & validator ──────────────────────────────────────────────

pub fn metadata_table_json() -> Value {
    json!({"name": "storage_meta", "keys": ["meta_key"], "columns": ["meta_key", "meta_value"]})
}

pub fn metadata_policy_json() -> Value {
    json!({
        "authority_uuid": "validate-source-uuid;archive-only;keep-target-authority",
        "schema_version": "require-current-source-schema;archive-only;keep-native-schema",
        "raw_archive_stored_bytes": "validate-u64;archive-original;recompute-native-from-imported-archives",
        "project_brain_cutover_v1": "require-complete-if-present;archive-only;import-current-project-brain-domains",
    })
}

pub fn validate_metadata_row(
    key: Option<&str>,
    value: &Value,
    schema_version: i64,
) -> RpcResult<()> {
    let Some(key) = key else {
        return Err(RpcError::value(
            "source metadata key has no native migration semantics",
        ));
    };
    if !matches!(
        key,
        "authority_uuid"
            | "schema_version"
            | "raw_archive_stored_bytes"
            | "project_brain_cutover_v1"
    ) {
        return Err(RpcError::value(
            "source metadata key has no native migration semantics",
        ));
    }
    let Some(text) = value.as_str() else {
        return Err(RpcError::value("source metadata value must be text"));
    };
    match key {
        "authority_uuid" => {
            Uuid::parse_str(text)
                .map_err(|_| RpcError::value("source authority UUID is invalid"))?;
        }
        "project_brain_cutover_v1" => {
            if text != "complete" {
                return Err(RpcError::value(
                    "source Project Brain cutover is incomplete",
                ));
            }
        }
        "raw_archive_stored_bytes" => {
            let valid = !text.is_empty()
                && text.len() <= 20
                && text.bytes().all(|b| b.is_ascii_digit())
                && text.parse::<u64>().is_ok();
            if !valid {
                return Err(RpcError::value("source raw archive counter is invalid"));
            }
        }
        "schema_version" => {
            let valid = text.trim().parse::<i64>().ok() == Some(schema_version);
            if !valid {
                return Err(RpcError::value("source schema version is invalid"));
            }
        }
        _ => unreachable!(),
    }
    Ok(())
}

// ── Retired & Retired-Large tables & builders ────────────────────────────────

pub fn retired_tables_json() -> Value {
    json!([
        {"name": "error_resolutions", "keys": ["fingerprint"], "columns": ["fingerprint", "logger_name", "sample_message", "resolved_by", "ticket", "notes", "resolved_at", "updated_at"]},
        {"name": "project_charter", "keys": ["project_path"], "columns": ["project_path", "content", "decisions", "updated_by_conv", "updated_at", "version"]},
        {"name": "project_status_snapshots", "keys": ["project_path", "seq"], "columns": ["project_path", "seq", "snapshot_id", "narrative", "pillar_state", "trigger", "ts"]},
        {"name": "project_watch_items", "keys": ["item_id"], "columns": ["item_id", "project_path", "kind", "text", "status", "promoted", "response_fingerprint", "created_by_conv", "created_at", "updated_at", "promoted_text", "promoted_at"]},
        {"name": "project_watch_responses", "keys": ["item_id", "seq"], "columns": ["item_id", "seq", "project_path", "response", "pillar_state", "trigger", "ts"]},
        {"name": "recent_projects", "keys": ["path"], "columns": ["path", "count", "last_used"]},
        {"name": "scheduled_tasks", "keys": ["id"], "columns": ["id", "name", "schedule", "task_type", "command", "description", "enabled", "notify_on_failure", "notify_on_success", "max_runtime", "last_run", "last_result", "last_status", "run_count", "fail_count", "created_at", "updated_at", "target_conv_id", "source_conv_id", "tools_config", "poll_count", "last_poll_at", "last_poll_decision", "last_poll_reason", "last_execution_at", "last_execution_task_id", "last_execution_status", "execution_count", "max_executions", "expires_at", "condition_kind", "condition_command", "condition_regex", "promotion_streak", "fallback_streak", "promoted_at"]},
        {"name": "timer_watchers", "keys": ["id"], "columns": ["id", "conv_id", "source_task_id", "check_instruction", "check_command", "continuation_message", "poll_interval", "max_polls", "poll_count", "status", "tools_config", "created_at", "updated_at", "triggered_at", "cancelled_at", "execution_task_id", "last_poll_at", "last_poll_decision", "last_poll_reason", "condition_kind", "condition_command", "condition_regex", "promotion_streak", "fallback_streak", "promoted_at", "origin"]},
        {"name": "timer_poll_log", "keys": ["id"], "columns": ["id", "timer_id", "poll_time", "decision", "reason", "check_output", "tokens_used", "model", "poll_id", "raw_output", "tier", "predicate_matched", "llm_agreed"]},
        {"name": "proactive_poll_log", "keys": ["id"], "columns": ["id", "task_id", "poll_time", "decision", "reason", "status_snapshot", "model", "tokens_used", "execution_task_id", "tier", "predicate_matched", "llm_agreed"]},
        {"name": "users", "keys": ["id"], "columns": ["id", "username", "display_name", "password_hash", "created_at"]},
        {"name": "schema_meta", "keys": ["key"], "columns": ["key", "value"]},
        {"name": "scoped_sequences", "keys": ["namespace", "scope_key"], "columns": ["namespace", "scope_key", "value"]},
        {"name": "conversations_fts_config", "keys": ["k"], "columns": ["k", "v"]},
        {"name": "pricing_cache", "keys": ["key"], "columns": ["key", "value", "updated_at"]},
        {"name": "rate_limit_events", "keys": ["id"], "columns": ["id", "endpoint", "ip", "ts_ms"]},
        metadata_table_json(),
    ])
}

pub fn retired_large_tables_json() -> Value {
    json!([
        {"keys": ["id", "user_id"], "columns": ["id", "user_id", "title", "messages", "created_at", "updated_at", "settings", "msg_count", "search_text", "rev", "messages_rows_rev"], "name": "conversations", "retiredLarge": true},
        {"keys": ["conv_id", "seq"], "columns": ["conv_id", "seq", "msg_id", "role", "content", "content_json", "thinking", "translated_content", "meta", "meta_light", "message_ts", "billing_meta", "created_at", "updated_at", "translation_state"], "name": "conversation_messages", "retiredLarge": true},
        {"keys": ["turn_id"], "columns": ["turn_id", "conversation_id", "user_id", "lane_id", "parent_turn_id", "ordinal", "actor", "kind", "run_id", "status", "current_attempt_id", "projection", "projection_revision", "settlement", "created_at", "updated_at"], "name": "conversation_turns", "retiredLarge": true},
        {"keys": ["attempt_id"], "columns": ["attempt_id", "conversation_id", "turn_id", "command_id", "task_id", "operation", "status", "base_projection_revision", "resume_anchor", "config", "error", "created_at", "started_at", "settled_at", "superseded_at"], "name": "generation_attempts", "retiredLarge": true},
        {"keys": ["task_id"], "columns": ["task_id", "conv_id", "content", "thinking", "error", "status", "tool_rounds", "search_results", "metadata", "segments", "created_at", "completed_at", "abort_requested_at", "abort_source"], "name": "task_results", "retiredLarge": true},
        {"keys": ["id"], "columns": ["id", "conv_id", "messages_json", "summary", "created_at", "trigger", "task_id", "round_num", "model", "tokens_before", "tokens_after", "msgs_before", "msgs_after", "reason"], "name": "transcript_archive", "retiredLarge": true},
        {"keys": ["id"], "columns": ["id", "conv_id", "payload", "config", "position", "kind", "priority", "created_at", "leased_until", "lease_task_id"], "name": "message_queue", "retiredLarge": true},
        {"name": "conversations_fts_content", "keys": ["id"], "columns": ["id", "c0"], "retiredLarge": true},
    ])
}

fn op_retired_document(payload: &Value) -> RpcResult<Value> {
    let table_name = payload
        .get("table_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let columns = payload.get("columns").cloned().unwrap_or_else(|| json!([]));
    let keys = payload.get("keys").cloned().unwrap_or_else(|| json!([]));
    let identity_cells = payload.get("identity_cells").unwrap_or(&Value::Null);
    let cells = payload.get("cells").cloned().unwrap_or_else(|| json!([]));
    let namespace = payload
        .get("namespace")
        .and_then(Value::as_str)
        .unwrap_or("migration.retired_sqlite.v1");

    if table_name == "storage_meta" {
        let meta_key = payload.get("meta_key").and_then(Value::as_str);
        let meta_value = payload.get("meta_value").unwrap_or(&Value::Null);
        let schema_version = payload
            .get("schema_version")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        validate_metadata_row(meta_key, meta_value, schema_version)
            .map_err(|e| import_err(e.message))?;
    }
    let id_canon = canonical_json_ascii(identity_cells)?;
    let key = format!("{table_name}:{}", sha256_hex(id_canon.as_bytes()));
    let body = json!({
        "format": 1,
        "table": table_name,
        "columns": columns,
        "primaryKeyColumns": keys,
        "cells": cells,
    });
    let value_json = canonical_json_utf8(&body)?;
    Ok(json!({
        "namespace": namespace,
        "key": key,
        "version": 1,
        "updated_at_ms": 1,
        "value_json": value_json,
    }))
}

fn op_retired_large_key(payload: &Value) -> RpcResult<Value> {
    let table_name = payload
        .get("table_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let key_cells = payload.get("key_cells").unwrap_or(&Value::Null);
    let canon = canonical_json_ascii(key_cells)?;
    Ok(Value::String(format!(
        "{table_name}:{}",
        sha256_hex(canon.as_bytes())
    )))
}

fn op_retired_large_root(payload: &Value) -> RpcResult<Value> {
    let table_name = payload
        .get("table_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let columns = payload.get("columns").cloned().unwrap_or_else(|| json!([]));
    let keys = payload.get("keys").cloned().unwrap_or_else(|| json!([]));
    let key_raw = payload.get("key").unwrap_or(&Value::Null);
    let key_cells = payload
        .get("key_cells")
        .cloned()
        .unwrap_or_else(|| json!([]));
    let cells = payload.get("cells").cloned().unwrap_or_else(|| json!([]));
    let namespace = payload
        .get("namespace")
        .and_then(Value::as_str)
        .unwrap_or("migration.retired_sqlite_parts.v1");
    let max_root_bytes = payload
        .get("maximum_root_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(2 * 1024 * 1024) as usize;

    if canonical_json_ascii(key_raw)?.len() > 8192 {
        return Err(import_err("retired large archive key budget exceeded"));
    }
    let key_hash = sha256_hex(canonical_json_ascii(&key_cells)?.as_bytes());
    let rec_key = format!("{table_name}:{key_hash}");
    let body = json!({
        "format": 1,
        "kind": "row",
        "table": table_name,
        "columns": columns,
        "primaryKeyColumns": keys,
        "primaryKeyValues": key_cells,
        "cells": cells,
    });
    let result = json!({
        "namespace": namespace,
        "key": rec_key,
        "version": 1,
        "updated_at_ms": 1,
        "value_json": canonical_json_ascii(&body)?,
    });
    if canonical_json_ascii(&result)?.len() > max_root_bytes {
        return Err(import_err("retired large archive manifest budget exceeded"));
    }
    Ok(result)
}

fn op_retired_large_part(payload: &Value) -> RpcResult<Value> {
    let table_name = payload
        .get("table_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let key_cells = payload
        .get("key_cells")
        .cloned()
        .unwrap_or_else(|| json!([]));
    let column = payload.get("column").cloned().unwrap_or(json!(0));
    let index = payload.get("index").cloned().unwrap_or(json!(0));
    let data_hex = payload
        .get("data_hex")
        .and_then(Value::as_str)
        .unwrap_or("");
    let namespace = payload
        .get("namespace")
        .and_then(Value::as_str)
        .unwrap_or("migration.retired_sqlite_parts.v1");
    let key_hash = sha256_hex(canonical_json_ascii(&key_cells)?.as_bytes());
    let rec_key = format!(
        "{table_name}:{key_hash}:part:{}:{}",
        column.as_i64().unwrap_or(0),
        index.as_i64().unwrap_or(0)
    );
    let body = json!({
        "format": 1,
        "kind": "part",
        "table": table_name,
        "primaryKeyValues": key_cells,
        "column": column,
        "part": index,
        "data_hex": data_hex,
    });
    Ok(json!({
        "namespace": namespace,
        "key": rec_key,
        "version": 1,
        "updated_at_ms": 1,
        "value_json": canonical_json_ascii(&body)?,
    }))
}

// ── Project Brain legacy fold ────────────────────────────────────────────────

pub const PROJECT_BRAIN_CONSUMED_TABLES: &[&str] = &[
    "project_events",
    "project_tasks",
    "storage_board_tasks",
    "storage_watch_items",
    "storage_watch_responses",
    "storage_watch_runs",
];

fn pb_text(value: Option<&Value>, limit: usize) -> String {
    let s = match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => {
            if *b {
                "True".into()
            } else {
                "False".into()
            }
        }
        Some(Value::Number(n)) => n.to_string(),
        Some(other) => other.to_string(),
    };
    s.chars().take(limit).collect()
}

fn pb_nonneg(value: Option<&Value>) -> RpcResult<i64> {
    match value {
        None | Some(Value::Null) => Ok(0),
        Some(Value::Bool(_)) => Err(RpcError::value("boolean is not a legacy timestamp")),
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                Ok(i.max(0))
            } else if let Some(f) = n.as_f64() {
                Ok((f as i64).max(0))
            } else {
                Err(RpcError::value("legacy Project Brain timestamp is invalid"))
            }
        }
        Some(Value::String(s)) => {
            if s.is_empty() {
                Ok(0)
            } else {
                let parsed = s
                    .trim()
                    .parse::<i64>()
                    .map_err(|_| RpcError::value("legacy Project Brain timestamp is invalid"))?;
                Ok(parsed.max(0))
            }
        }
        _ => Err(RpcError::value("legacy Project Brain timestamp is invalid")),
    }
}

fn op_project_brain_fold(payload: &Value) -> RpcResult<Value> {
    let items = payload
        .get("items")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let latest_responses = payload.get("latest_responses").and_then(Value::as_object);
    let timestamp = payload
        .get("timestamp")
        .and_then(Value::as_i64)
        .unwrap_or(0);

    let trailing_re = Regex::new(r"[/\\]+$").expect("valid regex");
    let mut projects: BTreeMap<(i64, String), Vec<Value>> = BTreeMap::new();

    for row in items {
        let Some(obj) = row.as_object() else {
            continue;
        };
        let owner_user_id = pb_nonneg(obj.get("user_id"))?;
        if owner_user_id < 1 {
            return Err(RpcError::value("legacy watch item has no owner"));
        }
        let raw_project = pb_text(obj.get("project_path"), 4096);
        let normalized_project = trailing_re.replace(&raw_project, "").into_owned();
        if normalized_project.is_empty() {
            continue;
        }
        let item_id = pb_text(obj.get("item_id"), 128);
        let latest = match latest_responses
            .and_then(|m| m.get(&item_id))
            .and_then(Value::as_object)
        {
            Some(resp) => {
                let resp_text = pb_text(resp.get("response"), 4000);
                if !resp_text.trim().is_empty() {
                    Some(json!({
                        "text": resp_text,
                        "trigger": pb_text(resp.get("trigger"), 64),
                        "timestamp": pb_nonneg(resp.get("ts"))?,
                    }))
                } else {
                    None
                }
            }
            None => None,
        };
        let kind_raw = pb_text(obj.get("kind"), 64);
        let kind = if kind_raw.is_empty() {
            "concern".to_owned()
        } else {
            kind_raw
        };
        let status_raw = pb_text(obj.get("status"), 32);
        let status = if status_raw.is_empty() || status_raw == "open" {
            "active"
        } else {
            "resolved"
        };
        projects
            .entry((owner_user_id, normalized_project))
            .or_default()
            .push(json!({
                "id": item_id,
                "kind": kind,
                "text": pb_text(obj.get("text"), 4000),
                "status": status,
                "sourceConversationId": pb_text(obj.get("created_by_conv"), 256),
                "createdAt": pb_nonneg(obj.get("created_at"))?,
                "updatedAt": pb_nonneg(obj.get("updated_at"))?,
                "latestResult": latest,
            }));
    }

    let mut docs = Vec::with_capacity(projects.len());
    for ((owner_user_id, project_key), watch) in projects {
        let projection = json!({
            "version": 1,
            "ownerUserId": owner_user_id,
            "projectKey": project_key,
            "headSequence": 1,
            "checkpointSequence": 0,
            "workItems": [],
            "narratives": [],
            "charter": {"decisions": []},
            "checkers": [],
            "watch": watch,
            "cursors": {},
        });
        let canonical = canonical_json_ascii(&projection)?;
        docs.push(json!({
            "owner_user_id": owner_user_id,
            "project_key": project_key,
            "head_sequence": 1,
            "checkpoint_sequence": 0,
            "projection_json": canonical,
            "projection": projection,
            "updated_at_ms": timestamp,
        }));
    }
    Ok(Value::Array(docs))
}

// ── Retired search verifier ──────────────────────────────────────────────────

const RETIRED_SEARCH_POLICY: &str = "fts5-internal-index-with-archived-content-and-config";

fn normalize_ws_lower(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn op_verify_retired_search(payload: &Value) -> RpcResult<Value> {
    let plan = payload.get("plan").unwrap_or(&Value::Null);
    if plan
        .get("retiredSearchRebuildPolicy")
        .and_then(Value::as_str)
        != Some(RETIRED_SEARCH_POLICY)
    {
        return Ok(json!({}));
    }
    let Some(domains_arr) = plan.get("domains").and_then(Value::as_array) else {
        return Ok(json!({}));
    };
    let mut domain_tables: HashMap<&str, &Value> = HashMap::new();
    for d in domains_arr {
        if let (Some(name), Some(tables)) = (d.get("name").and_then(Value::as_str), d.get("tables"))
        {
            domain_tables.insert(name, tables);
        }
    }
    let req_config =
        json!([{"name": "conversations_fts_config", "keys": ["k"], "columns": ["k", "v"]}]);
    let req_content = json!([{"name": "conversations_fts_content", "keys": ["id"], "columns": ["id", "c0"], "retiredLarge": true}]);
    if domain_tables
        .get("retired.conversations_fts_config")
        .copied()
        != Some(&req_config)
        || domain_tables
            .get("retired_large.conversations_fts_content")
            .copied()
            != Some(&req_content)
    {
        return Ok(json!({}));
    }

    let expected_defs: &[(&str, &str, &str)] = &[
        ("conversations_fts", "virtual", "CREATE VIRTUAL TABLE conversations_fts USING fts5(search_text, tokenize='unicode61')"),
        ("conversations_fts_config", "shadow", "CREATE TABLE 'conversations_fts_config'(k PRIMARY KEY, v) WITHOUT ROWID"),
        ("conversations_fts_content", "shadow", "CREATE TABLE 'conversations_fts_content'(id INTEGER PRIMARY KEY, c0)"),
        ("conversations_fts_data", "shadow", "CREATE TABLE 'conversations_fts_data'(id INTEGER PRIMARY KEY, block BLOB)"),
        ("conversations_fts_docsize", "shadow", "CREATE TABLE 'conversations_fts_docsize'(id INTEGER PRIMARY KEY, sz BLOB)"),
        ("conversations_fts_idx", "shadow", "CREATE TABLE 'conversations_fts_idx'(segid, term, pgno, PRIMARY KEY(segid, term)) WITHOUT ROWID"),
    ];
    let Some(actual_defs) = payload.get("definitions").and_then(Value::as_object) else {
        return Ok(json!({}));
    };
    for &(name, kind, sql) in expected_defs {
        let Some(actual) = actual_defs.get(name).and_then(Value::as_object) else {
            return Ok(json!({}));
        };
        if actual.get("kind").and_then(Value::as_str) != Some(kind) {
            return Ok(json!({}));
        }
        let actual_sql = actual.get("sql").and_then(Value::as_str).unwrap_or("");
        if normalize_ws_lower(actual_sql) != normalize_ws_lower(sql) {
            return Ok(json!({}));
        }
    }
    let mut out = Map::new();
    for derived in [
        "conversations_fts",
        "conversations_fts_data",
        "conversations_fts_docsize",
        "conversations_fts_idx",
    ] {
        out.insert(
            derived.into(),
            json!({
                "proof": RETIRED_SEARCH_POLICY,
                "archivedInputTables": ["conversations_fts_content", "conversations_fts_config"],
                "action": "reconstruct-from-archived-logical-rows;do-not-activate-retired-search",
            }),
        );
    }
    Ok(Value::Object(out))
}

// ── Retired transport & reconstructible projections ──────────────────────────

const RETIRED_TRANSPORT_POLICY: &str =
    "retired-ttl-bounded-transport-log;no-live-writer;superseded-by-mapped-successor-stream";

fn mapped_tables_from_plan(plan: &Value) -> HashSet<String> {
    let mut set = HashSet::new();
    if let Some(domains) = plan.get("domains").and_then(Value::as_array) {
        for d in domains {
            if let Some(tables) = d.get("tables").and_then(Value::as_array) {
                for t in tables {
                    if let Some(name) = t.get("name").and_then(Value::as_str) {
                        set.insert(name.to_owned());
                    }
                }
            }
        }
    }
    set
}

fn op_verify_retired_transport(payload: &Value) -> RpcResult<Value> {
    let plan = payload.get("plan").unwrap_or(&Value::Null);
    let source_tables: HashSet<String> = payload
        .get("source_tables")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let mapped = mapped_tables_from_plan(plan);
    let mut out = Map::new();
    for (legacy, successor) in [
        ("attempt_events", "storage_attempt_events"),
        ("task_events", "storage_events"),
    ] {
        if source_tables.contains(legacy)
            && !mapped.contains(legacy)
            && source_tables.contains(successor)
        {
            out.insert(
                legacy.into(),
                json!({
                    "proof": RETIRED_TRANSPORT_POLICY,
                    "archivedInputTables": [successor],
                    "action": "drop-after-successor-stream-verified;ttl-retained-transport-only;no-unique-durable-rows",
                }),
            );
        }
    }
    Ok(Value::Object(out))
}

fn op_verify_reconstructible_projections(payload: &Value) -> RpcResult<Value> {
    let plan = payload.get("plan").unwrap_or(&Value::Null);
    let source_tables: HashSet<String> = payload
        .get("source_tables")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let mapped = mapped_tables_from_plan(plan);
    let mut out = Map::new();

    if let Some(guards) = payload.get("event_read_guards").and_then(Value::as_object) {
        let valid_schema = guards
            .get("schema_valid")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let rows = guards.get("rows").and_then(Value::as_array);
        if valid_schema
            && source_tables.contains("storage_events")
            && mapped.contains("storage_events")
        {
            if let Some(rows) = rows {
                let all_ok = rows.iter().all(|row| {
                    let Some(o) = row.as_object() else {
                        return false;
                    };
                    let task_ok = o
                        .get("task_id")
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.is_empty() && s.len() <= 512);
                    let src_ok = o.get("source_id").and_then(Value::as_str).is_some_and(|s| {
                        s.len() == 32 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                    });
                    let av_ok = o
                        .get("append_version")
                        .and_then(Value::as_i64)
                        .is_some_and(|n| n >= 0);
                    let pv_ok = o
                        .get("prune_version")
                        .and_then(Value::as_i64)
                        .is_some_and(|n| n >= 0);
                    task_ok && src_ok && av_ok && pv_ok
                });
                if all_ok {
                    out.insert(
                        "storage_event_read_guards".into(),
                        json!({
                            "proof": "exact-event-read-witness-metadata;lease-scoped;no-durable-payload",
                            "archivedInputTables": ["storage_events"],
                            "action": "invalidate-old-lease-stamps;rebuild-from-target-event-authority",
                        }),
                    );
                }
            }
        }
    }

    if !source_tables.contains("storage_conversation_turns") {
        return Ok(Value::Object(out));
    }
    if source_tables.contains("storage_projection_outbox")
        && !mapped.contains("storage_projection_outbox")
    {
        out.insert(
            "storage_projection_outbox".into(),
            json!({
                "proof": "transient-projection-dirty-marker-queue",
                "archivedInputTables": ["storage_conversation_turns"],
                "action": "reproject-from-durable-turns;transient-markers-not-durable",
            }),
        );
    }
    if source_tables.contains("storage_turn_search") && !mapped.contains("storage_turn_search") {
        out.insert(
            "storage_turn_search".into(),
            json!({
                "proof": "rebuildable-search-materialization-from-durable-turns",
                "archivedInputTables": ["storage_conversation_turns"],
                "action": "rebuild-from-durable-turn-search-text;reset-and-reproject",
            }),
        );
    }
    let checkpoint_has_rows = payload
        .get("checkpoint_has_rows")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    if source_tables.contains("storage_turn_projection_checkpoints")
        && !mapped.contains("storage_turn_projection_checkpoints")
        && !checkpoint_has_rows
    {
        out.insert(
            "storage_turn_projection_checkpoints".into(),
            json!({
                "proof": "reconstructible-live-turn-projection-checkpoint",
                "archivedInputTables": ["storage_conversation_turns", "storage_attempt_events"],
                "action": "rebuild-from-turn-head-and-attempt-replay;only-classified-when-empty;populated-state-blocks-import-upstream",
            }),
        );
    }
    Ok(Value::Object(out))
}

// ── Trading mirrors verifier ─────────────────────────────────────────────────

fn op_verify_trading_mirrors(payload: &Value) -> RpcResult<Value> {
    let manifest = payload.get("manifest").unwrap_or(&Value::Null);
    let max_ops = payload
        .get("max_operations")
        .and_then(Value::as_u64)
        .unwrap_or(256) as usize;
    let plugin_rows = payload
        .get("plugin_rows")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let legacy_tables = payload.get("legacy_tables").and_then(Value::as_object);

    let Some(operations) = manifest.get("operations").and_then(Value::as_array) else {
        return Err(RpcError::value("invalid trading mirror manifest"));
    };
    if manifest.get("namespace").and_then(Value::as_str) != Some("tofu.trading")
        || operations.len() > max_ops
    {
        return Err(RpcError::value("invalid trading mirror manifest"));
    }
    let mut declarations: BTreeMap<String, &Value> = BTreeMap::new();
    for op in operations {
        if op.get("action").and_then(Value::as_str) != Some("legacy_scan") {
            continue;
        }
        let Some(name) = op.get("legacy_table").and_then(Value::as_str) else {
            return Err(RpcError::value("invalid trading mirror declaration"));
        };
        if !name.starts_with("trading_")
            || op.get("table").and_then(Value::as_str) != Some("rows")
            || declarations.contains_key(name)
        {
            return Err(RpcError::value("invalid trading mirror declaration"));
        }
        declarations.insert(name.to_owned(), op);
    }
    if declarations.is_empty() {
        return Ok(json!({}));
    }

    let mut plugin_hashes: HashMap<String, BTreeMap<[u8; 32], usize>> = declarations
        .keys()
        .map(|k| (k.clone(), BTreeMap::new()))
        .collect();
    for doc in plugin_rows {
        if let Some(name) = doc.get("logical_table").and_then(Value::as_str) {
            if let Some(counter) = plugin_hashes.get_mut(name) {
                let row = doc.get("row").unwrap_or(&Value::Null);
                let canon = canonical_json_utf8(row)?;
                *counter.entry(sha256_bytes(canon.as_bytes())).or_insert(0) += 1;
            }
        }
    }

    let mut result = Map::new();
    if let Some(legacy_map) = legacy_tables {
        for name in declarations.keys() {
            let Some(rows) = legacy_map.get(name).and_then(Value::as_array) else {
                continue;
            };
            let mut src_hashes: BTreeMap<[u8; 32], usize> = BTreeMap::new();
            for row in rows {
                let canon = canonical_json_utf8(row)?;
                *src_hashes
                    .entry(sha256_bytes(canon.as_bytes()))
                    .or_insert(0) += 1;
            }
            if plugin_hashes.get(name) == Some(&src_hashes) {
                let mut hasher = Sha256::new();
                let mut row_total = 0usize;
                for (digest, count) in &src_hashes {
                    row_total += *count;
                    for _ in 0..*count {
                        hasher.update(digest);
                    }
                }
                result.insert(
                    name.clone(),
                    json!({
                        "authorityTable": "storage_plugin_rows",
                        "namespace": "tofu.trading",
                        "rows": row_total,
                        "sha256": hex::encode(hasher.finalize()),
                        "proof": "exact-current-row-multiset;all-source-columns",
                    }),
                );
            }
        }
    }
    Ok(Value::Object(result))
}

fn op_mirrors_parse_declarations(payload: &Value) -> RpcResult<Value> {
    let manifest = payload.get("manifest").unwrap_or(&Value::Null);
    let max_ops = payload
        .get("max_operations")
        .and_then(Value::as_u64)
        .unwrap_or(256) as usize;
    let Some(operations) = manifest.get("operations").and_then(Value::as_array) else {
        return Err(RpcError::value("invalid trading mirror manifest"));
    };
    if manifest.get("namespace").and_then(Value::as_str) != Some("tofu.trading")
        || operations.len() > max_ops
    {
        return Err(RpcError::value("invalid trading mirror manifest"));
    }
    let mut declarations = Map::new();
    for op in operations {
        if op.get("action").and_then(Value::as_str) != Some("legacy_scan") {
            continue;
        }
        let Some(name) = op.get("legacy_table").and_then(Value::as_str) else {
            return Err(RpcError::value("invalid trading mirror declaration"));
        };
        if !name.starts_with("trading_")
            || op.get("table").and_then(Value::as_str) != Some("rows")
            || declarations.contains_key(name)
        {
            return Err(RpcError::value("invalid trading mirror declaration"));
        }
        declarations.insert(name.to_owned(), op.clone());
    }
    Ok(Value::Object(declarations))
}

// ── Coverage verdict builder ─────────────────────────────────────────────────

fn op_coverage_verdict(payload: &Value) -> RpcResult<Value> {
    let plan_id = payload.get("plan_id").and_then(Value::as_str).unwrap_or("");
    let observations = payload
        .get("observations")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mirrors = payload.get("mirrors").and_then(Value::as_object);
    let rebuilds = payload.get("rebuilds").and_then(Value::as_object);
    let legacy_fold = payload.get("legacy_fold").and_then(Value::as_object);

    let mut blockers = Vec::new();
    for row in &observations {
        let Some(obj) = row.as_object() else {
            continue;
        };
        let populated = obj
            .get("populated")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mapped = obj.get("mapped").and_then(Value::as_bool).unwrap_or(false);
        let Some(table) = obj.get("table").and_then(Value::as_str) else {
            continue;
        };
        if populated
            && !mapped
            && !mirrors.is_some_and(|m| m.contains_key(table))
            && !rebuilds.is_some_and(|m| m.contains_key(table))
            && !legacy_fold.is_some_and(|m| m.contains_key(table))
        {
            blockers.push(Value::String(table.to_owned()));
        }
    }
    Ok(json!({
        "planId": plan_id,
        "scope": "source-table-coverage-only",
        "sourceTableCoverageComplete": blockers.is_empty(),
        "unmappedPopulatedTables": blockers,
        "verifiedMirrors": payload.get("mirrors").cloned().unwrap_or_else(|| json!({})),
        "mirrorVerificationFailed": payload.get("mirror_error").and_then(Value::as_bool).unwrap_or(false),
        "verifiedRebuilds": payload.get("rebuilds").cloned().unwrap_or_else(|| json!({})),
        "rebuildVerificationFailed": payload.get("rebuild_error").and_then(Value::as_bool).unwrap_or(false),
        "verifiedLegacyCutover": payload.get("legacy_fold").cloned().unwrap_or_else(|| json!({})),
        "legacyCutoverVerificationFailed": payload.get("legacy_fold_error").and_then(Value::as_bool).unwrap_or(false),
        "tables": observations,
    }))
}

// ── Offline maintenance SQL builders ─────────────────────────────────────────

fn quote_sql_ident(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}

fn op_offline_retention_queries(payload: &Value) -> RpcResult<Value> {
    let attempt_cutoff_ms = payload
        .get("attempt_cutoff_ms")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let now_ms = payload.get("now_ms").and_then(Value::as_i64).unwrap_or(0);
    let aggregate = payload
        .get("aggregate")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let last_settled_ms = payload
        .get("last_settled_ms")
        .and_then(Value::as_i64)
        .unwrap_or(-1);
    let last_attempt_id = payload
        .get("last_attempt_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let streaming_retention_ms = payload
        .get("streaming_retention_ms")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let structural_retention_ms = payload
        .get("structural_retention_ms")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let mut structural_types: Vec<String> = payload
        .get("structural_event_types")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    structural_types.sort();
    let placeholders = vec!["?"; structural_types.len()].join(",");

    let (attempt_proj, task_proj, attempt_suffix, task_suffix) = if aggregate {
        (
            "count(*), COALESCE(sum(length(CAST(old.payload AS BLOB))), 0)",
            "count(*), COALESCE(sum(length(CAST(payload AS BLOB))), 0)",
            "",
            "",
        )
    } else {
        (
            "old.rowid, length(CAST(old.payload AS BLOB))",
            "rowid, length(CAST(payload AS BLOB))",
            " ORDER BY old.created_at, old.rowid LIMIT ?",
            " ORDER BY ts_ms, rowid LIMIT ?",
        )
    };

    let (sidecar_sql, sidecar_params) = if aggregate {
        (
            "SELECT count(*), COALESCE(sum(length(CAST(events.payload_json AS BLOB))), 0) \
             FROM storage_attempt_events AS events \
             JOIN storage_generation_attempts AS attempts \
             ON attempts.attempt_id = events.attempt_id \
             WHERE attempts.status NOT IN ('pending','running') \
             AND attempts.settled_at IS NOT NULL \
             AND attempts.settled_at < ? \
             AND NOT EXISTS (SELECT 1 FROM storage_conversation_changes AS changes \
             WHERE changes.attempt_id=attempts.attempt_id \
             AND changes.attempt_sequence IS NOT NULL)",
            json!([attempt_cutoff_ms]),
        )
    } else {
        (
            "SELECT attempt_id, settled_at \
             FROM storage_generation_attempts \
             WHERE status NOT IN ('pending','running') \
             AND settled_at IS NOT NULL AND settled_at < ? \
             AND NOT EXISTS (SELECT 1 FROM storage_conversation_changes AS changes \
             WHERE changes.attempt_id=storage_generation_attempts.attempt_id \
             AND changes.attempt_sequence IS NOT NULL) \
             AND (settled_at > ? OR (settled_at = ? AND attempt_id > ?)) \
             ORDER BY settled_at, attempt_id LIMIT 64",
            json!([
                attempt_cutoff_ms,
                last_settled_ms,
                last_settled_ms,
                last_attempt_id
            ]),
        )
    };

    let mut streaming_params: Vec<Value> = vec![json!(now_ms - streaming_retention_ms)];
    let mut structural_params: Vec<Value> = vec![json!(now_ms - structural_retention_ms)];
    for t in &structural_types {
        streaming_params.push(Value::String(t.clone()));
        structural_params.push(Value::String(t.clone()));
    }

    Ok(json!({
        "storage_attempt_events": {
            "table": "storage_attempt_events",
            "required_tables": [
                "storage_attempt_events",
                "storage_generation_attempts",
                "storage_conversation_changes",
            ],
            "sql": sidecar_sql,
            "params": sidecar_params,
        },
        "attempt_events": {
            "table": "attempt_events",
            "sql": format!(
                "SELECT {attempt_proj} FROM attempt_events AS old \
                 WHERE old.created_at < ? AND EXISTS (\
                 SELECT 1 FROM attempt_events AS newer \
                 WHERE newer.attempt_id = old.attempt_id \
                 AND newer.seq > old.seq){attempt_suffix}"
            ),
            "params": [attempt_cutoff_ms],
        },
        "task_events_streaming": {
            "table": "task_events",
            "sql": format!(
                "SELECT {task_proj} FROM task_events \
                 WHERE ts_ms < ? AND type NOT IN ({placeholders}){task_suffix}"
            ),
            "params": streaming_params,
        },
        "task_events_structural": {
            "table": "task_events",
            "sql": format!(
                "SELECT {task_proj} FROM task_events \
                 WHERE ts_ms < ? AND type IN ({placeholders}){task_suffix}"
            ),
            "params": structural_params,
        },
    }))
}

fn op_offline_portable_table_ddl(payload: &Value) -> RpcResult<Value> {
    let table = payload.get("table").and_then(Value::as_str).unwrap_or("");
    let columns = payload
        .get("columns")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let derived: HashSet<&str> = payload
        .get("derived_types")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let type_map = payload.get("type_map").and_then(Value::as_object);

    let mut primary_key = Vec::new();
    let mut defs = Vec::new();
    for col in columns {
        let Some(obj) = col.as_object() else {
            continue;
        };
        let name = obj.get("name").and_then(Value::as_str).unwrap_or("");
        if obj.get("pk").and_then(Value::as_bool).unwrap_or(false) {
            primary_key.push(quote_sql_ident(name));
        }
        let udt = obj.get("udt_name").and_then(Value::as_str).unwrap_or("");
        if derived.contains(udt) {
            continue;
        }
        let mapped = type_map
            .and_then(|m| m.get(udt))
            .and_then(Value::as_str)
            .unwrap_or("TEXT");
        let nullable = obj.get("nullable").and_then(Value::as_bool).unwrap_or(true);
        let mut def = format!("{} {mapped}", quote_sql_ident(name));
        if !nullable {
            def.push_str(" NOT NULL");
        }
        defs.push(def);
    }
    if !primary_key.is_empty() {
        defs.push(format!("PRIMARY KEY ({})", primary_key.join(", ")));
    }
    Ok(Value::String(format!(
        "CREATE TABLE {} ({})",
        quote_sql_ident(table),
        defs.join(", ")
    )))
}

fn op_offline_portable_column_ddl(payload: &Value) -> RpcResult<Value> {
    let table = payload.get("table").and_then(Value::as_str).unwrap_or("");
    let col = payload.get("column").and_then(Value::as_object);
    let type_map = payload.get("type_map").and_then(Value::as_object);
    let name = col
        .and_then(|c| c.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let udt = col
        .and_then(|c| c.get("udt_name"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let mapped = type_map
        .and_then(|m| m.get(udt))
        .and_then(Value::as_str)
        .unwrap_or("TEXT");
    Ok(Value::String(format!(
        "ALTER TABLE {} ADD COLUMN {} {mapped}",
        quote_sql_ident(table),
        quote_sql_ident(name),
    )))
}

// ── Dispatch ─────────────────────────────────────────────────────────────────

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "migration.checkpoint.validate_binding" => op_checkpoint_validate_binding(payload),
        "migration.checkpoint.validate_envelope" => op_checkpoint_validate_envelope(payload),
        "migration.checkpoint.plan_publish" => op_checkpoint_plan_publish(payload),
        "migration.checkpoint.record_prefix" => op_checkpoint_record_prefix(payload),
        "migration.metadata.policy" => Ok(json!({
            "table": metadata_table_json(),
            "policy": metadata_policy_json(),
        })),
        "migration.metadata.validate" => {
            let key = payload.get("meta_key").and_then(Value::as_str);
            let value = payload.get("meta_value").unwrap_or(&Value::Null);
            let schema_version = payload
                .get("schema_version")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            validate_metadata_row(key, value, schema_version)?;
            Ok(json!({"valid": true}))
        }
        "migration.retired.tables" => Ok(retired_tables_json()),
        "migration.retired.document" => op_retired_document(payload),
        "migration.retired_large.tables" => Ok(retired_large_tables_json()),
        "migration.retired_large.key" => op_retired_large_key(payload),
        "migration.retired_large.root" => op_retired_large_root(payload),
        "migration.retired_large.part" => op_retired_large_part(payload),
        "migration.project_brain.consumed_tables" => Ok(json!(PROJECT_BRAIN_CONSUMED_TABLES)),
        "migration.project_brain.fold" => op_project_brain_fold(payload),
        "migration.search.verify" => op_verify_retired_search(payload),
        "migration.transport.verify_retired" => op_verify_retired_transport(payload),
        "migration.transport.verify_projections" => op_verify_reconstructible_projections(payload),
        "migration.mirrors.parse_declarations" => op_mirrors_parse_declarations(payload),
        "migration.mirrors.verify" => op_verify_trading_mirrors(payload),
        "migration.coverage.verdict" => op_coverage_verdict(payload),
        "migration.offline.retention_queries" => op_offline_retention_queries(payload),
        "migration.offline.portable_table_ddl" => op_offline_portable_table_ddl(payload),
        "migration.offline.portable_column_ddl" => op_offline_portable_column_ddl(payload),
        _ => Err(RpcError::value(format!(
            "unknown migration helper op: {op}"
        ))),
    }
}
