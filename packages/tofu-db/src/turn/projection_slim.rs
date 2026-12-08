//! Single-authority Turn projection slimming and structural deduplication.
//!
//! Problem: long-running Coordinator / agent Turns previously stored up to 18 MB
//! per settled Turn due to four structural redundancies:
//! 1. Provider-private replay ciphertext (`_responsesItems`,
//!    `_anthropicContentBlocks`, `thinkingSignature`, segment `signature`) left
//!    behind on settled Turns even though browser/SSE readers strip them and
//!    post-terminal execution never replays them.
//! 2. Tool outputs and arguments duplicated verbatim across `toolRounds[*]`
//!    (`toolContent` + `toolArgs`), `segments[*]` (`result.content` + `input`),
//!    and nested `toolRounds[*].results[*]`.
//! 3. Per-round `apiRounds[*]` carrying verbose debug telemetry
//!    (`promptAdmission`, `cacheBreak`, `toolCalls`, `cost.pricingSnapshot`,
//!    internal `usage._*` maps other than `_reasoning_resolution`).
//! 4. Archived historical `timingTrace` retaining raw `clientObservations`,
//!    `statusHistory`, and non-compaction `spans` arrays forever.
//!
//! Two tiers preserve every live diagnostic and billing invariant with zero
//! tuning hyperparameters:
//! - [`slim_terminal_projection`]: runs automatically at Turn terminal commit
//!   (items 1–3; preserves `timingTrace` for immediate post-settlement client
//!   observations and live diagnostics).
//! - [`slim_archived_turn_projection`]: superset run during historical storage
//!   slimming / maintenance (items 1–4 + compacting duplicate `toolRounds.results`
//!   payload dumps while preserving UI badge/status metadata).

use std::collections::HashMap;
use std::io;

use serde_json::{json, Map, Value};

use crate::authority::AuthorityDatabase;
use crate::entity::EntityKey;
use crate::generated_tofudb_ir::{MAX_TURN_SNAPSHOT_BYTES, TURN_DOCUMENT_NAMESPACE};

const PROVIDER_REPLAY_ROUND_KEYS: [&str; 3] = [
    "_responsesItems",
    "_anthropicContentBlocks",
    "thinkingSignature",
];
const API_ROUND_TELEMETRY_KEYS: [&str; 3] = ["promptAdmission", "cacheBreak", "toolCalls"];
/// UI presentation metadata keys retained inside `toolRounds[*].results[*]` when
/// `toolContent` already stores the tool output text.
const RESULT_METADATA_KEEP_KEYS: [&str; 17] = [
    "badge",
    "writeOk",
    "isError",
    "backgroundCommandId",
    "status",
    "artifactRef",
    "title",
    "url",
    "query",
    "count",
    "total",
    "ok",
    "error",
    "kind",
    "path",
    "filePath",
    "label",
];

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct SlimStats {
    pub changed: bool,
    pub stripped_provider_replay_fields: usize,
    pub deduplicated_segment_fields: usize,
    pub compacted_api_rounds: usize,
    pub compacted_timing_trace: bool,
    pub compacted_tool_results: usize,
}

/// Strip dead provider-private ciphertext, deduplicate `segments` against
/// `toolRounds`, and compact verbose `apiRounds` telemetry on a terminal Turn
/// projection. Preserves `timingTrace` (for immediate post-settlement
/// `clientObservations`), all visible prose (`content`, `thinking`,
/// `translatedContent`), billing/usage fields (`usage`, `cost`, `apiRounds`
/// token/cost/receipt keys, `usage._reasoning_resolution`), and valid
/// `tool_use` segment object structure (`result` remains a JSON object).
pub(crate) fn slim_terminal_projection(projection: &mut Map<String, Value>) -> SlimStats {
    let mut stats = SlimStats::default();

    // Pass 1: strip dead provider-private replay keys on `toolRounds[*]` and
    // index which toolCallIds hold canonical `toolArgs` / `toolContent`.
    let mut round_fields: HashMap<String, (bool, bool)> = HashMap::new();
    if let Some(Value::Array(rounds)) = projection.get_mut("toolRounds") {
        for round in rounds.iter_mut() {
            let Some(obj) = round.as_object_mut() else {
                continue;
            };
            for key in PROVIDER_REPLAY_ROUND_KEYS {
                if obj.remove(key).is_some() {
                    stats.stripped_provider_replay_fields += 1;
                    stats.changed = true;
                }
            }
            if let Some(call_id) = obj
                .get("toolCallId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|id| !id.is_empty())
            {
                let has_args = obj.get("toolArgs").is_some_and(|v| !v.is_null());
                let has_content = obj.get("toolContent").is_some_and(Value::is_string);
                let entry = round_fields
                    .entry(call_id.to_owned())
                    .or_insert((false, false));
                entry.0 |= has_args;
                entry.1 |= has_content;
            }
        }
    }

    // Pass 2: strip `signature` from `segments[*]` and deduplicate `tool_use`
    // segment `input` & `result.content` when `toolRounds` already carries them.
    // `segment.result` ALWAYS remains a JSON object per `turn_projection_segments`.
    if let Some(Value::Array(segments)) = projection.get_mut("segments") {
        for segment in segments.iter_mut() {
            let Some(obj) = segment.as_object_mut() else {
                continue;
            };
            if obj.remove("signature").is_some() {
                stats.stripped_provider_replay_fields += 1;
                stats.changed = true;
            }
            if obj.get("type").and_then(Value::as_str) != Some("tool_use") {
                continue;
            }
            let Some((has_args, has_content)) = obj
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .and_then(|id| round_fields.get(id))
            else {
                continue;
            };
            if *has_args && obj.remove("input").is_some() {
                stats.deduplicated_segment_fields += 1;
                stats.changed = true;
            }
            if *has_content {
                if let Some(Value::Object(result_obj)) = obj.get_mut("result") {
                    if result_obj.remove("content").is_some() {
                        stats.deduplicated_segment_fields += 1;
                        stats.changed = true;
                    }
                }
            }
        }
    }

    // Pass 3: compact `apiRounds[*]` while preserving every field read by
    // `usage_projection`, billing receipts, `context-bar.js`, `finish_info.js`,
    // `turn-serving-route.ts`, and `turn-reasoning.ts`.
    if let Some(Value::Array(rounds)) = projection.get_mut("apiRounds") {
        for round in rounds.iter_mut() {
            let Some(obj) = round.as_object_mut() else {
                continue;
            };
            let mut round_changed = false;
            for key in API_ROUND_TELEMETRY_KEYS {
                if obj.remove(key).is_some() {
                    round_changed = true;
                }
            }
            if let Some(Value::Object(cost)) = obj.get_mut("cost") {
                if cost.remove("pricingSnapshot").is_some() {
                    round_changed = true;
                }
            }
            if let Some(Value::Object(usage)) = obj.get_mut("usage") {
                let before = usage.len();
                usage.retain(|key, _| !key.starts_with('_') || key == "_reasoning_resolution");
                if usage.len() != before {
                    round_changed = true;
                }
            }
            if round_changed {
                stats.compacted_api_rounds += 1;
                stats.changed = true;
            }
        }
    }

    stats
}

/// Historical/archived Turn slimming: runs [`slim_terminal_projection`] plus
/// compacts historical `timingTrace` arrays (`clientObservations`,
/// `statusHistory`, non-compaction `spans`) and strips duplicate payload dumps
/// inside `toolRounds[*].results[*]` when `toolContent` already holds the text.
pub(crate) fn slim_archived_turn_projection(projection: &mut Map<String, Value>) -> SlimStats {
    let mut stats = slim_terminal_projection(projection);

    // Pass 4: compact historical `timingTrace`, keeping summary/duration fields
    // read by `presentTurnExecutionTiming` and any `kind == "compaction"` spans
    // read by `activityEntryWithTiming`.
    if let Some(Value::Object(trace)) = projection.get_mut("timingTrace") {
        let mut trace_changed = false;
        if trace.remove("clientObservations").is_some() {
            trace_changed = true;
        }
        if trace.remove("statusHistory").is_some() {
            trace_changed = true;
        }
        if let Some(Value::Array(spans)) = trace.get_mut("spans") {
            let before = spans.len();
            spans.retain(|span| span.get("kind").and_then(Value::as_str) == Some("compaction"));
            if spans.len() != before {
                trace_changed = true;
            }
        }
        if trace_changed {
            trace.insert("compacted".to_owned(), Value::Bool(true));
            stats.compacted_timing_trace = true;
            stats.changed = true;
        }
    }

    // Pass 5: compact bloated `toolRounds[*].results[*]` payload dumps when
    // canonical `toolContent` is already present, preserving UI card metadata.
    if let Some(Value::Array(rounds)) = projection.get_mut("toolRounds") {
        for round in rounds.iter_mut() {
            let Some(obj) = round.as_object_mut() else {
                continue;
            };
            if !obj.get("toolContent").is_some_and(Value::is_string) {
                continue;
            }
            let Some(Value::Array(results)) = obj.get_mut("results") else {
                continue;
            };
            let mut results_changed = false;
            for item in results.iter_mut() {
                if let Some(item_obj) = item.as_object_mut() {
                    let before = item_obj.len();
                    item_obj.retain(|k, _| RESULT_METADATA_KEEP_KEYS.contains(&k.as_str()));
                    if item_obj.len() != before {
                        results_changed = true;
                    }
                }
            }
            let all_empty = results
                .iter()
                .all(|item| item.as_object().is_some_and(Map::is_empty));
            if all_empty && !results.is_empty() {
                obj.remove("results");
                results_changed = true;
            }
            if results_changed {
                stats.compacted_tool_results += 1;
                stats.changed = true;
            }
        }
    }

    stats
}

/// Fallback top-level projection patch when element-level diffing exceeds
/// `MAX_TURN_PROJECTION_PATCH_OPERATIONS` (e.g., settling a legacy multi-thousand
/// segment Turn immediately after upgrade). Produces at most one `set`/`remove`
/// operation per top-level projection key.
pub(crate) fn build_top_level_projection_patch(
    previous: &Map<String, Value>,
    next: &Map<String, Value>,
    base_revision: u64,
    next_revision: u64,
) -> Map<String, Value> {
    let mut operations = Vec::new();
    for key in previous.keys() {
        if !next.contains_key(key) {
            operations.push(json!({
                "op": "remove",
                "path": [key],
            }));
        }
    }
    for (key, value) in next {
        if previous.get(key) != Some(value) {
            operations.push(json!({
                "op": "set",
                "path": [key],
                "value": value,
            }));
        }
    }
    let mut patch = Map::new();
    patch.insert(
        "version".to_owned(),
        Value::from(crate::turn_projection_patch::PROJECTION_PATCH_VERSION),
    );
    patch.insert("baseRevision".to_owned(), Value::from(base_revision));
    patch.insert("projectionRevision".to_owned(), Value::from(next_revision));
    patch.insert("operations".to_owned(), Value::Array(operations));
    patch
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct TurnSlimReport {
    pub turns_scanned: u64,
    pub turns_slimmed: u64,
    pub bytes_before: u64,
    pub bytes_after: u64,
    pub bytes_reclaimed: u64,
}

/// Rewrite already-settled historical Turns of `conversation_id` through
/// [`slim_archived_turn_projection`], updating both `TURN_DOCUMENT_NAMESPACE`
/// (with metadata summaries) and `TURN_LANE_INDEX_NAMESPACE` (invalidating
/// derived `transcript_archive` pages) while keeping `projectionRevision` and
/// `updatedAt` unchanged. Commits in bounded transactions derived from
/// `crate::wal::MAX_TRANSACTION_BYTES` so even multi-thousand-turn
/// conversations never overflow the WAL transaction limit.
pub(crate) fn slim_conversation_turns(
    database: &mut AuthorityDatabase,
    tenant_id: u64,
    owner_user_id: u64,
    conversation_id: &str,
    execute: bool,
) -> io::Result<TurnSlimReport> {
    let prefix = super::keys_and_indexes::conversation_prefix(conversation_id)?;
    let (mut start, end) =
        EntityKey::prefix_range(tenant_id, owner_user_id, TURN_DOCUMENT_NAMESPACE, &prefix)?;
    let mut report = TurnSlimReport::default();
    let wal_flush_threshold = crate::wal::MAX_TRANSACTION_BYTES / 2;

    loop {
        let mut tx = database.begin(tenant_id, owner_user_id)?;
        let page = database.entity_scan(
            &mut tx,
            &start,
            &end,
            super::keys_and_indexes::INDEX_PAGE_ROWS,
        )?;
        if page.is_empty() {
            break;
        }
        let next_start = if page.len() < super::keys_and_indexes::INDEX_PAGE_ROWS {
            None
        } else {
            Some(super::keys_and_indexes::after_key(
                &page.last().expect("non-empty Turn page").0,
                &tx,
                TURN_DOCUMENT_NAMESPACE,
            )?)
        };

        let mut tx_written_bytes = 0usize;
        let mut tx_dirty = false;

        for (key, raw) in &page {
            let (logical_key, mut value, raw_bytes) =
                crate::versioned_document::materialize_stored_document_value_and_bytes_bounded(
                    database,
                    tenant_id,
                    owner_user_id,
                    raw,
                    super::keys_and_indexes::DOCUMENT_IDENTITY,
                    MAX_TURN_SNAPSHOT_BYTES,
                )?;
            let (physical_version, updated_at_ms) =
                crate::versioned_document::stored_document_version_and_updated_at(
                    raw,
                    super::keys_and_indexes::DOCUMENT_IDENTITY,
                    &logical_key,
                )?;
            report.turns_scanned += 1;

            let Some(turn_obj) = value.as_object_mut() else {
                continue;
            };
            let status = turn_obj.get("status").and_then(Value::as_str).unwrap_or("");
            if matches!(status, "pending" | "running") || turn_obj.contains_key("_projectionHead") {
                continue;
            }
            let lane_id = match turn_obj.get("laneId").and_then(Value::as_str) {
                Some(id) if !id.is_empty() => id.to_owned(),
                _ => continue,
            };
            let Some(ordinal) = turn_obj.get("ordinal").and_then(Value::as_u64) else {
                continue;
            };
            let Some(turn_id) = turn_obj
                .get("turnId")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .map(str::to_owned)
            else {
                continue;
            };
            let Some(projection_revision) = turn_obj
                .get("projectionRevision")
                .and_then(Value::as_u64)
                .filter(|revision| *revision > 0)
            else {
                continue;
            };
            let Some(Value::Object(projection)) = turn_obj.get_mut("projection") else {
                continue;
            };
            let stats = slim_archived_turn_projection(projection);
            if !stats.changed {
                continue;
            }
            let next_bytes = serde_json::to_vec(&value).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "slimmed Turn cannot be encoded")
            })?;
            if next_bytes.len() >= raw_bytes.len() {
                continue;
            }

            report.turns_slimmed += 1;
            report.bytes_before = report.bytes_before.saturating_add(raw_bytes.len() as u64);
            report.bytes_after = report.bytes_after.saturating_add(next_bytes.len() as u64);
            report.bytes_reclaimed = report
                .bytes_reclaimed
                .saturating_add((raw_bytes.len() - next_bytes.len()) as u64);

            if !execute {
                continue;
            }

            let est_wal_bytes = if crate::versioned_document::stores_inline(
                super::keys_and_indexes::DOCUMENT_IDENTITY,
                &logical_key,
                next_bytes.len(),
            ) {
                next_bytes.len().saturating_mul(2).saturating_add(2048)
            } else {
                4096
            };
            if tx_dirty && tx_written_bytes.saturating_add(est_wal_bytes) >= wal_flush_threshold {
                database.commit(tx)?;
                tx = database.begin(tenant_id, owner_user_id)?;
                tx_written_bytes = 0;
            }

            super::metadata_summary::put_document(
                database,
                &mut tx,
                crate::versioned_document::PutRequest {
                    key: key.clone(),
                    namespace: super::keys_and_indexes::DOCUMENT_IDENTITY.to_owned(),
                    logical_key,
                    value_json: next_bytes,
                    expected_version: Some(physical_version),
                    updated_at_ms,
                },
                MAX_TURN_SNAPSHOT_BYTES,
            )?;
            let updated_key = super::keys_and_indexes::updated_index_key(
                &tx,
                conversation_id,
                updated_at_ms,
                &turn_id,
            )?;
            database.entity_put(
                &mut tx,
                updated_key,
                super::keys_and_indexes::encode_updated_index_value(&turn_id, projection_revision)?,
            )?;
            let lane_key =
                super::keys_and_indexes::lane_index_key(&tx, conversation_id, &lane_id, ordinal)?;
            if database.entity_get(&mut tx, &lane_key)?.is_some() {
                let staged = database.entity_get(&mut tx, key)?.ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "staged slimmed Turn document disappeared",
                    )
                })?;
                super::keys_and_indexes::store_changed_lane_turn(
                    database,
                    &mut tx,
                    conversation_id,
                    &lane_id,
                    ordinal,
                    staged,
                )?;
            }
            tx_written_bytes = tx_written_bytes.saturating_add(est_wal_bytes);
            tx_dirty = true;
        }

        if execute && tx_dirty {
            database.commit(tx)?;
        } else {
            drop(tx);
        }

        match next_start {
            Some(cursor) => start = cursor,
            None => break,
        }
    }

    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slim_terminal_strips_replay_ciphertext_dedupes_segments_and_compacts_api_rounds() {
        let mut projection = json!({
            "content": "Final answer",
            "thinking": "Reasoning summary",
            "toolRounds": [{
                "toolCallId": "call_1",
                "toolName": "read_file",
                "toolArgs": "{\"path\":\"a.rs\"}",
                "toolContent": "file body content",
                "status": "done",
                "_responsesItems": [{"encrypted_content": "gAAAAABr_huge_blob"}],
                "_anthropicContentBlocks": [{"type": "thinking", "signature": "sig"}],
                "thinkingSignature": "sig2",
                "results": [{"badge": "ok", "conversationSearch": {"items": [1, 2, 3]}}]
            }],
            "segments": [
                {"type": "thinking", "text": "step", "signature": "sig3"},
                {
                    "type": "tool_use",
                    "id": "call_1",
                    "name": "read_file",
                    "input": "{\"path\":\"a.rs\"}",
                    "result": {"status": "done", "content": "file body content"}
                },
                {"type": "text", "text": "Final answer", "terminal": true, "deliverable": true}
            ],
            "apiRounds": [{
                "round": 1,
                "model": "claude-sonnet-4-5",
                "providerId": "anthropic",
                "usageReceiptId": "rcpt_1",
                "promptAdmission": {"tokens": 120000, "details": ["huge"]},
                "cacheBreak": {"reason": "none"},
                "toolCalls": [{"name": "read_file"}],
                "cost": {
                    "costUsd": 0.05,
                    "inputTokens": 1000,
                    "pricingSnapshot": {"rates": {"input": 3, "output": 15}}
                },
                "usage": {
                    "prompt_tokens": 1000,
                    "completion_tokens": 200,
                    "trace_id": "tr_1",
                    "_reasoning_resolution": {"actualMode": "exact", "actualValue": "high"},
                    "_dispatch": {"huge": "debug"},
                    "_cache_exchange": {"huge": "debug"}
                }
            }],
            "timingTrace": {
                "version": 1,
                "taskId": "task-1",
                "status": "completed",
                "running": false,
                "clockSource": "server-monotonic",
                "coverage": "full",
                "tStart": 1000,
                "tEnd": 2500,
                "totalMs": 1500,
                "clientObservations": [{"observationId": "obs-1"}],
                "statusHistory": [{"status": "running"}],
                "spans": [
                    {"kind": "llm", "status": "done", "tStart": 1000, "tEnd": 2000},
                    {"kind": "compaction", "status": "done", "tStart": 2000, "tEnd": 2200}
                ]
            }
        })
        .as_object()
        .unwrap()
        .clone();

        let term_stats = slim_terminal_projection(&mut projection);
        assert!(term_stats.changed);
        assert_eq!(term_stats.stripped_provider_replay_fields, 4);
        assert_eq!(term_stats.deduplicated_segment_fields, 2);
        assert_eq!(term_stats.compacted_api_rounds, 1);

        // Provider replay fields gone; canonical toolArgs & toolContent preserved.
        let r0 = &projection["toolRounds"][0];
        assert!(r0.get("_responsesItems").is_none());
        assert!(r0.get("_anthropicContentBlocks").is_none());
        assert!(r0.get("thinkingSignature").is_none());
        assert_eq!(r0["toolContent"], "file body content");
        assert_eq!(r0["toolArgs"], "{\"path\":\"a.rs\"}");

        // Segment deduplicated while `result` stays a valid JSON object.
        let seg_think = &projection["segments"][0];
        assert!(seg_think.get("signature").is_none());
        let seg_tool = &projection["segments"][1];
        assert!(seg_tool.get("input").is_none());
        assert!(seg_tool["result"].is_object());
        assert_eq!(seg_tool["result"]["status"], "done");
        assert!(seg_tool["result"].get("content").is_none());

        // `apiRounds` preserves billing, trace_id, and `_reasoning_resolution`, drops debug bloat.
        let a0 = &projection["apiRounds"][0];
        assert!(a0.get("promptAdmission").is_none());
        assert!(a0.get("cacheBreak").is_none());
        assert!(a0.get("toolCalls").is_none());
        assert!(a0["cost"].get("pricingSnapshot").is_none());
        assert_eq!(a0["cost"]["costUsd"], 0.05);
        assert_eq!(a0["usage"]["prompt_tokens"], 1000);
        assert_eq!(a0["usage"]["trace_id"], "tr_1");
        assert_eq!(a0["usage"]["_reasoning_resolution"]["actualValue"], "high");
        assert!(a0["usage"].get("_dispatch").is_none());
        assert!(a0["usage"].get("_cache_exchange").is_none());

        // Terminal slimming keeps `timingTrace.clientObservations` intact for live diagnostics.
        assert_eq!(
            projection["timingTrace"]["clientObservations"][0]["observationId"],
            "obs-1"
        );

        // Archived slimming compacts `timingTrace` (preserving compaction spans + duration)
        // and strips bloated `results` payload dumps while keeping UI badge metadata.
        let arch_stats = slim_archived_turn_projection(&mut projection);
        assert!(arch_stats.changed);
        assert!(arch_stats.compacted_timing_trace);
        assert_eq!(arch_stats.compacted_tool_results, 1);
        assert!(projection["timingTrace"]
            .get("clientObservations")
            .is_none());
        assert!(projection["timingTrace"].get("statusHistory").is_none());
        assert_eq!(projection["timingTrace"]["totalMs"], 1500);
        assert_eq!(
            projection["timingTrace"]["spans"].as_array().unwrap().len(),
            1
        );
        assert_eq!(projection["timingTrace"]["spans"][0]["kind"], "compaction");
        assert_eq!(projection["toolRounds"][0]["results"][0]["badge"], "ok");
        assert!(projection["toolRounds"][0]["results"][0]
            .get("conversationSearch")
            .is_none());

        // Idempotency: a second pass reports zero changes.
        let again = slim_archived_turn_projection(&mut projection);
        assert!(!again.changed);
    }

    #[test]
    fn slim_conversation_storage_slims_turns_and_archives_idempotently() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = AuthorityDatabase::initialize(dir.path()).unwrap();
        let tenant = 1u64;
        let owner = 1u64;
        let conv_id = "conv-slim-e2e";

        // 1. Create conversation header.
        let mut tx = db.begin_with_identity_claim_scopes(tenant, owner).unwrap();
        crate::conversation_header::create(
            &db,
            &mut tx,
            &crate::conversation_header::CreateRequest {
                conversation_id: conv_id.to_owned(),
                title: "Slim E2E".to_owned(),
                settings_json: b"{}".to_vec(),
                created_at_ms: 1_000,
                updated_at_ms: 1_000,
                committed_at_ms: 1_000,
            },
        )
        .unwrap();
        db.commit(tx).unwrap();

        // 2. Write a settled Turn with legacy bloat (provider ciphertext, duplicate
        //    segment payloads, verbose apiRounds, and timingTrace clientObservations).
        let huge_blob = "X".repeat(8_192);
        let bloated_turn = json!({
            "conversationId": conv_id,
            "turnId": "turn-1",
            "laneId": "main",
            "ordinal": 1,
            "actor": "assistant",
            "kind": "reply",
            "status": "completed",
            "projectionRevision": 7,
            "updatedAt": 2_000,
            "projection": {
                "content": "Visible final answer",
                "toolRounds": [{
                    "toolCallId": "call_1",
                    "toolName": "read_file",
                    "toolArgs": "{\"path\":\"src/lib.rs\"}",
                    "toolContent": huge_blob,
                    "status": "done",
                    "_responsesItems": [{"encrypted_content": "Y".repeat(4_096)}],
                    "results": [{"badge": "ok", "rawPayload": "Z".repeat(2_048)}]
                }],
                "segments": [{
                    "type": "tool_use",
                    "id": "call_1",
                    "name": "read_file",
                    "input": "{\"path\":\"src/lib.rs\"}",
                    "result": {"status": "done", "content": huge_blob}
                }],
                "apiRounds": [{
                    "round": 1,
                    "model": "claude-sonnet-4-5",
                    "promptAdmission": {"huge": "W".repeat(2_048)},
                    "cost": {"costUsd": 0.12, "pricingSnapshot": {"input": 3}},
                    "usage": {
                        "prompt_tokens": 500,
                        "completion_tokens": 100,
                        "_dispatch": {"trace": "Q".repeat(2_048)},
                        "_reasoning_resolution": {"actualMode": "exact", "actualValue": "high"}
                    }
                }],
                "timingTrace": {
                    "version": 1,
                    "totalMs": 900,
                    "clientObservations": [{"id": "obs-1", "raw": "P".repeat(1_024)}],
                    "statusHistory": [{"status": "running"}],
                    "spans": [
                        {"kind": "llm", "tStart": 0, "tEnd": 800},
                        {"kind": "compaction", "tStart": 800, "tEnd": 900}
                    ]
                }
            }
        });
        let mut tx = db.begin_with_identity_claim_scopes(tenant, owner).unwrap();
        let turn_key = crate::turn::keys_and_indexes::turn_key(&tx, conv_id, "turn-1").unwrap();
        let logical_key = crate::turn::keys_and_indexes::turn_logical_key(conv_id, "turn-1");
        crate::turn::metadata_summary::put_document(
            &db,
            &mut tx,
            crate::versioned_document::PutRequest {
                key: turn_key.clone(),
                namespace: crate::turn::keys_and_indexes::DOCUMENT_IDENTITY.to_owned(),
                logical_key,
                value_json: serde_json::to_vec(&bloated_turn).unwrap(),
                expected_version: None,
                updated_at_ms: 2_000,
            },
            MAX_TURN_SNAPSHOT_BYTES,
        )
        .unwrap();
        let staged = db.entity_get(&mut tx, &turn_key).unwrap().unwrap();
        crate::turn::keys_and_indexes::store_changed_lane_turn(
            &db, &mut tx, conv_id, "main", 1, staged,
        )
        .unwrap();

        // 3. Create two legacy bloated compaction archives: arch-1 (superseded)
        //    and arch-2 (latest active completed). Slimming should strip `messages`
        //    on both, delete superseded `post_messages` on arch-1, and preserve
        //    latest active `post_messages` on arch-2 along with both summaries.
        for (aid, ts) in [("arch-1", 2_500u64), ("arch-2", 3_500u64)] {
            crate::compaction_archive::create(
                &db,
                &mut tx,
                &crate::compaction_archive::CreateRequest {
                    archive_id: aid.to_owned(),
                    conversation_id: conv_id.to_owned(),
                    archive_scope: String::new(),
                    messages_json: serde_json::to_vec(
                        &json!([{"role": "user", "content": "M".repeat(4_096)}]),
                    )
                    .unwrap(),
                    summary: format!("Summary for {aid}"),
                    receipt_json: serde_json::to_vec(&json!({"status": "completed"})).unwrap(),
                    trigger: "auto".to_owned(),
                    task_id: String::new(),
                    round_num: 1,
                    model: "claude-sonnet-4-5".to_owned(),
                    tokens_before: 80_000,
                    tokens_after: 12_000,
                    msgs_before: 120,
                    msgs_after: 18,
                    reason: "budget".to_owned(),
                    created_at_ms: ts,
                    committed_at_ms: ts,
                },
            )
            .unwrap();
            crate::compaction_archive::update_summary(
                &db,
                &mut tx,
                &crate::compaction_archive::UpdateSummaryRequest {
                    archive_id: aid.to_owned(),
                    archive_scope: String::new(),
                    summary: format!("Preserved archive summary {aid}"),
                    tokens_after: 12_000,
                    msgs_after: 18,
                    receipt_json: Some(
                        serde_json::to_vec(&json!({"status": "completed"})).unwrap(),
                    ),
                    post_messages_json: Some(
                        serde_json::to_vec(
                            &json!([{"role": "assistant", "content": "A".repeat(2_048)}]),
                        )
                        .unwrap(),
                    ),
                    committed_at_ms: ts + 100,
                },
            )
            .unwrap();
        }
        db.commit(tx).unwrap();

        // Dry-run reports exact savings without mutating storage.
        let plan = db
            .slim_conversation_storage(tenant, owner, Some(conv_id), false)
            .unwrap();
        assert!(!plan.executed);
        assert_eq!(plan.conversations_scanned, 1);
        assert_eq!(plan.turns_scanned, 1);
        assert_eq!(plan.turns_slimmed, 1);
        assert!(plan.turn_bytes_reclaimed > 14_000);
        assert_eq!(plan.archives_scanned, 2);
        assert_eq!(plan.archives_slimmed, 2);
        assert!(plan.archive_bytes_reclaimed > 10_000);

        // Execute rewrites both Turn + Archives durably.
        let exec = db
            .slim_conversation_storage(tenant, owner, None, true)
            .unwrap();
        assert!(exec.executed);
        assert_eq!(exec.turns_slimmed, 1);
        assert_eq!(exec.archives_slimmed, 2);
        assert_eq!(exec.turn_bytes_reclaimed, plan.turn_bytes_reclaimed);
        assert_eq!(exec.archive_bytes_reclaimed, plan.archive_bytes_reclaimed);

        // Verify visible Turn content, billing usage, compaction span, and lane index survive.
        let mut verify_tx = db.begin(tenant, owner).unwrap();
        let lane_key =
            crate::turn::keys_and_indexes::lane_index_key(&verify_tx, conv_id, "main", 1).unwrap();
        let lane_raw = db.entity_get(&mut verify_tx, &lane_key).unwrap().unwrap();
        let (_, lane_doc, _) =
            crate::versioned_document::materialize_stored_document_value_and_bytes_bounded(
                &db,
                tenant,
                owner,
                &lane_raw,
                crate::turn::keys_and_indexes::DOCUMENT_IDENTITY,
                MAX_TURN_SNAPSHOT_BYTES,
            )
            .unwrap();
        assert_eq!(lane_doc["projectionRevision"], 7);
        assert_eq!(lane_doc["projection"]["content"], "Visible final answer");
        assert_eq!(
            lane_doc["projection"]["toolRounds"][0]["toolContent"],
            huge_blob
        );
        assert!(lane_doc["projection"]["toolRounds"][0]
            .get("_responsesItems")
            .is_none());
        assert_eq!(
            lane_doc["projection"]["apiRounds"][0]["cost"]["costUsd"],
            0.12
        );
        assert_eq!(
            lane_doc["projection"]["apiRounds"][0]["usage"]["_reasoning_resolution"]["actualValue"],
            "high"
        );
        assert_eq!(
            lane_doc["projection"]["timingTrace"]["spans"]
                .as_array()
                .unwrap()
                .len(),
            1
        );

        // Verify archive summaries, receipts, counts, and latest active post_messages survive
        // while superseded post_messages and all raw pre-compaction messages are reclaimed.
        let arch1_bytes = crate::compaction_archive::get(
            &db,
            &mut verify_tx,
            &crate::compaction_archive::GetRequest {
                conversation_id: conv_id.to_owned(),
                archive_id: "arch-1".to_owned(),
                archive_scope: String::new(),
                include_messages: true,
                include_post_messages: true,
            },
        )
        .unwrap()
        .unwrap();
        let arch1: Value = serde_json::from_slice(&arch1_bytes).unwrap();
        assert_eq!(
            arch1["archive"]["summary"],
            "Preserved archive summary arch-1"
        );
        assert_eq!(arch1["archive"]["msgsBefore"], 120);
        assert_eq!(arch1["archive"]["tokensBefore"], 80_000);
        assert_eq!(arch1["messages"], json!([]));
        assert!(arch1["postMessages"].is_null());

        let arch2_bytes = crate::compaction_archive::get(
            &db,
            &mut verify_tx,
            &crate::compaction_archive::GetRequest {
                conversation_id: conv_id.to_owned(),
                archive_id: "arch-2".to_owned(),
                archive_scope: String::new(),
                include_messages: true,
                include_post_messages: true,
            },
        )
        .unwrap()
        .unwrap();
        let arch2: Value = serde_json::from_slice(&arch2_bytes).unwrap();
        assert_eq!(
            arch2["archive"]["summary"],
            "Preserved archive summary arch-2"
        );
        assert_eq!(arch2["messages"], json!([]));
        assert!(arch2["postMessages"].is_array());
        drop(verify_tx);

        // Second execute pass is completely idempotent.
        let second = db
            .slim_conversation_storage(tenant, owner, Some(conv_id), true)
            .unwrap();
        assert_eq!(second.turns_slimmed, 0);
        assert_eq!(second.archives_slimmed, 0);
        assert_eq!(second.turn_bytes_reclaimed, 0);
        assert_eq!(second.archive_bytes_reclaimed, 0);
    }
}
