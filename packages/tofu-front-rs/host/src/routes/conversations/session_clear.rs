//! Non-destructive conversation session clear (`POST /api/v4/conversations/{conv_id}/clear-session`)
//! and sync-snapshot floor slicing.
//!
//! Problem: long-lived Global Router, Project Coordinator, and ordinary threads
//! accumulate hundreds of turns, stressing both LLM working context and browser
//! rendering. Physically deleting turns or rotating `conversationId` breaks
//! running Workers (`parent_conversation_id`), Review Loops, Coordinator Task
//! Boards (`bindingRevision`), Deliverables provenance, Proactive Questions,
//! Lead Inbox, Watches, and IM channel bindings.
//!
//! Decision: append a canonical settled `session_boundary` Turn on `main`
//! (which atomically resets Context Ledger frame 0 and emits a
//! `requiresSnapshot` sync activity event on both TofuDB and SQL authorities)
//! and record a server-owned `_sessionBoundary` floor pointer in conversation
//! settings. `GET /sync` serves `ordinal >= floorOrdinal` by default while
//! `GET /turns/history` continues paging earlier turns on demand.

use super::*;
use crate::routes::projects::read_progress_head;
use crate::routes::router::{
    is_proactive_question_open, list_namespace_records, read_coordination_binding,
    watchdog_home_location, QUESTIONS_NAMESPACE, WORKER_ASSIGNMENT_NAMESPACE,
};
use std::collections::HashSet;
use std::path::Path;

pub(super) const SESSION_BOUNDARY_SETTING_KEY: &str = "_sessionBoundary";
pub(super) const SESSION_BOUNDARY_KIND: &str = "session_boundary";
const TOOL_DISCLOSURE_NAMESPACE: &str = "tool_disclosure_state_v1";
const LAYER1_PREFIX_SNAPSHOT_NAMESPACE: &str = "session_layer1_prefix_v1";
const DELIVERABLES_CACHE_NAMESPACE: &str = "lead_deliverables_turn_facts_v1";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SessionBoundaryMeta {
    pub epoch: i64,
    pub floor_ordinal: i64,
    pub archived_turn_count: i64,
    pub mode: String,
    pub boundary_turn_id: Option<String>,
}

impl SessionBoundaryMeta {
    pub(super) fn to_public_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("epoch".to_owned(), Value::from(self.epoch.max(1)));
        obj.insert(
            "floorOrdinal".to_owned(),
            Value::from(self.floor_ordinal.max(0)),
        );
        obj.insert(
            "archivedTurnCount".to_owned(),
            Value::from(self.archived_turn_count.max(0)),
        );
        obj.insert("mode".to_owned(), Value::String(self.mode.clone()));
        if let Some(tid) = self.boundary_turn_id.as_deref().filter(|s| !s.is_empty()) {
            obj.insert("boundaryTurnId".to_owned(), Value::String(tid.to_owned()));
        }
        Value::Object(obj)
    }
}

fn normalize_mode(raw: Option<&str>) -> &'static str {
    match raw.map(str::trim) {
        Some("blank") => "blank",
        _ => "handoff",
    }
}

fn parse_boundary_meta_from_object(
    obj: &Map<String, Value>,
    fallback_ordinal: Option<i64>,
    fallback_turn_id: Option<&str>,
) -> Option<SessionBoundaryMeta> {
    let floor_ordinal = obj
        .get("floorOrdinal")
        .and_then(Value::as_i64)
        .or(fallback_ordinal)
        .filter(|&v| v >= 0)?;
    let epoch = obj
        .get("epoch")
        .and_then(Value::as_i64)
        .filter(|&v| v >= 1)
        .unwrap_or(1);
    let archived_turn_count = obj
        .get("archivedTurnCount")
        .and_then(Value::as_i64)
        .filter(|&v| v >= 0)
        .unwrap_or(floor_ordinal);
    let mode = normalize_mode(obj.get("mode").and_then(Value::as_str)).to_owned();
    let boundary_turn_id = obj
        .get("boundaryTurnId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or(fallback_turn_id.filter(|s| !s.is_empty()))
        .map(str::to_owned);
    Some(SessionBoundaryMeta {
        epoch,
        floor_ordinal,
        archived_turn_count,
        mode,
        boundary_turn_id,
    })
}

fn extract_boundary_from_settings(raw_settings: Option<&Value>) -> Option<SessionBoundaryMeta> {
    let sb = raw_settings
        .and_then(Value::as_object)
        .and_then(|s| s.get(SESSION_BOUNDARY_SETTING_KEY))
        .and_then(Value::as_object)?;
    parse_boundary_meta_from_object(sb, None, None)
}

fn extract_latest_boundary_from_turns(turns: &[Value]) -> Option<SessionBoundaryMeta> {
    let mut best: Option<SessionBoundaryMeta> = None;
    for turn in turns {
        let Some(obj) = turn.as_object() else {
            continue;
        };
        if obj.get("laneId").and_then(Value::as_str) != Some("main") {
            continue;
        }
        if obj.get("kind").and_then(Value::as_str) != Some(SESSION_BOUNDARY_KIND) {
            continue;
        }
        let ord = obj.get("ordinal").and_then(Value::as_i64).unwrap_or(-1);
        if ord < 0 {
            continue;
        }
        let tid = obj.get("turnId").and_then(Value::as_str);
        let parsed = obj
            .get("projection")
            .and_then(Value::as_object)
            .and_then(|p| p.get("sessionBoundary"))
            .and_then(Value::as_object)
            .and_then(|sb| parse_boundary_meta_from_object(sb, Some(ord), tid))
            .map(|mut meta| {
                // The boundary Turn's committed main-lane ordinal is authoritative.
                meta.floor_ordinal = ord;
                meta
            })
            .unwrap_or_else(|| SessionBoundaryMeta {
                epoch: 1,
                floor_ordinal: ord,
                archived_turn_count: ord,
                mode: "handoff".to_owned(),
                boundary_turn_id: tid.filter(|s| !s.is_empty()).map(str::to_owned),
            });
        if best
            .as_ref()
            .is_none_or(|cur| parsed.floor_ordinal >= cur.floor_ordinal)
        {
            best = Some(parsed);
        }
    }
    best
}

/// Apply the durable session floor to a `/sync` snapshot before per-turn
/// hydration and serialization.
///
/// Self-heals when a `session_boundary` Turn committed on `main` ahead of the
/// settings pointer by taking the higher `floor_ordinal` of the two.
pub(super) fn apply_sync_session_boundary_floor(
    raw_settings: Option<&Value>,
    turns: &mut Vec<Value>,
    attempts: &mut Vec<Value>,
    turn_window: &mut Option<Map<String, Value>>,
) -> Option<SessionBoundaryMeta> {
    let from_settings = extract_boundary_from_settings(raw_settings);
    let from_turns = extract_latest_boundary_from_turns(turns);
    let boundary = match (from_settings, from_turns) {
        (Some(s), Some(t)) => {
            if t.floor_ordinal >= s.floor_ordinal {
                t
            } else {
                s
            }
        }
        (Some(s), None) => s,
        (None, Some(t)) => t,
        (None, None) => return None,
    };

    let floor = boundary.floor_ordinal;
    let total_turns_hint = turn_window
        .as_ref()
        .and_then(|w| w.get("totalTurns"))
        .and_then(Value::as_i64)
        .unwrap_or_else(|| {
            let max_ord = turns
                .iter()
                .filter(|t| t.get("laneId").and_then(Value::as_str) == Some("main"))
                .filter_map(|t| t.get("ordinal").and_then(Value::as_i64))
                .max()
                .map(|m| m + 1)
                .unwrap_or(0);
            max_ord.max(turns.len() as i64)
        });

    let mut retained_main_ids: HashSet<String> = HashSet::new();
    let mut dropped_any_main = false;
    let mut min_retained_main_ordinal: Option<i64> = None;

    for turn in turns.iter() {
        if turn.get("laneId").and_then(Value::as_str) == Some("main") {
            let ord = turn.get("ordinal").and_then(Value::as_i64).unwrap_or(-1);
            if ord >= floor {
                if let Some(tid) = turn.get("turnId").and_then(Value::as_str) {
                    retained_main_ids.insert(tid.to_owned());
                }
                min_retained_main_ordinal = Some(match min_retained_main_ordinal {
                    Some(cur) => cur.min(ord),
                    None => ord,
                });
            } else if ord >= 0 {
                dropped_any_main = true;
            }
        }
    }

    // Collect branch lanes anchored on retained main-lane turns so pre-floor
    // branches are excluded along with their main-lane parents.
    let mut retained_ids = retained_main_ids.clone();
    loop {
        let mut added = false;
        for turn in turns.iter() {
            if turn.get("laneId").and_then(Value::as_str) == Some("main") {
                continue;
            }
            let Some(tid) = turn.get("turnId").and_then(Value::as_str) else {
                continue;
            };
            if retained_ids.contains(tid) {
                continue;
            }
            if turn
                .get("parentTurnId")
                .and_then(Value::as_str)
                .is_some_and(|pid| retained_ids.contains(pid))
            {
                retained_ids.insert(tid.to_owned());
                added = true;
            }
        }
        if !added {
            break;
        }
    }

    turns.retain(|turn| {
        if turn.get("laneId").and_then(Value::as_str) == Some("main") {
            turn.get("ordinal").and_then(Value::as_i64).unwrap_or(-1) >= floor
        } else {
            turn.get("turnId")
                .and_then(Value::as_str)
                .is_some_and(|tid| retained_ids.contains(tid))
        }
    });

    attempts.retain(|att| {
        att.get("turnId")
            .and_then(Value::as_str)
            .is_some_and(|tid| retained_ids.contains(tid))
    });

    if floor > 0 || dropped_any_main {
        let existing_has_more = turn_window
            .as_ref()
            .and_then(|w| w.get("hasMore"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let existing_next_before = turn_window
            .as_ref()
            .and_then(|w| w.get("nextBeforeOrdinal"))
            .and_then(Value::as_i64);
        // If the post-boundary epoch itself already exceeds the snapshot tail
        // window (so `existing_next_before > floor`), preserve its cursor;
        // otherwise anchor `nextBeforeOrdinal` at the session floor so the
        // user can load archived pre-clear turns on demand.
        let (has_more, next_before) = match (existing_has_more, existing_next_before) {
            (true, Some(nb)) if nb > floor => (true, Some(nb)),
            _ => {
                let anchor = min_retained_main_ordinal.unwrap_or(floor);
                if anchor > 0 {
                    (true, Some(anchor))
                } else {
                    (false, None)
                }
            }
        };
        let mut window = turn_window.take().unwrap_or_default();
        window.insert("laneId".to_owned(), Value::String("main".to_owned()));
        window.insert(
            "nextBeforeOrdinal".to_owned(),
            next_before.map(Value::from).unwrap_or(Value::Null),
        );
        window.insert("hasMore".to_owned(), Value::Bool(has_more));
        window.insert(
            "totalTurns".to_owned(),
            Value::from(total_turns_hint.max(floor + 1)),
        );
        *turn_window = Some(window);
    }

    Some(boundary)
}

fn truncate_preview(text: &str, max_chars: usize) -> String {
    let compact: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = compact.chars();
    let collected: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{collected}…")
    } else {
        collected
    }
}

fn is_terminal_board_status(status: &str) -> bool {
    matches!(
        status.trim().to_ascii_lowercase().as_str(),
        "completed" | "done" | "cancelled" | "canceled" | "failed" | "archived" | "pruned"
    )
}

fn is_active_worker_status(status: &str) -> bool {
    matches!(
        status.trim().to_ascii_lowercase().as_str(),
        "running"
            | "pending"
            | "queued"
            | "claimed"
            | "active"
            | "in_progress"
            | "awaiting_review"
            | "needs_review"
            | "reviewing"
            | "reworking"
            | "blocked"
            | "paused"
            | "waiting_human"
    )
}

struct ContinuitySnapshot {
    open_tasks: Vec<Value>,
    active_workers: Vec<Value>,
    open_questions: Vec<Value>,
    deliverables_count: usize,
    pending_queue_count: usize,
    state_brief: String,
    recent_intent: Vec<String>,
    total_main_turns: i64,
    last_main_ordinal: Option<i64>,
    last_turn_is_boundary: bool,
    last_turn_boundary_mode: Option<String>,
    has_live_turn: bool,
}

async fn load_recent_main_turns(
    routes: &NativeRoutes,
    owner_id: i64,
    conv_id: &str,
) -> Result<(Vec<Value>, i64), RouteStorageError> {
    let mut expected_seq = 0_u64;
    for _ in 0..4 {
        let mut payload = Map::new();
        payload.insert(
            "conversation_id".to_owned(),
            Value::String(conv_id.to_owned()),
        );
        payload.insert("user_id".to_owned(), Value::from(owner_id));
        payload.insert("lane_id".to_owned(), Value::String("main".to_owned()));
        payload.insert("before_ordinal".to_owned(), Value::from(i64::MAX));
        payload.insert("limit".to_owned(), Value::from(24));
        payload.insert("sync_sequence".to_owned(), Value::from(expected_seq));
        let res = routes.query("turn.sync.page", payload).await?;
        if res.is_null() {
            return Ok((Vec::new(), 0));
        }
        let Some(obj) = res.as_object() else {
            return Ok((Vec::new(), 0));
        };
        if obj.get("stale").and_then(Value::as_bool) == Some(true) {
            if let Some(head) = obj.get("syncSequence").and_then(Value::as_u64) {
                if head != expected_seq {
                    expected_seq = head;
                    continue;
                }
            }
        }
        let turns = obj
            .get("turns")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let total_turns = obj
            .get("totalTurns")
            .and_then(Value::as_i64)
            .unwrap_or(turns.len() as i64);
        return Ok((turns, total_turns));
    }
    Ok((Vec::new(), 0))
}

fn read_state_md_brief(project_path: &str) -> String {
    if project_path.is_empty() {
        return String::new();
    }
    let state_file = Path::new(project_path)
        .join(".tofu")
        .join("memory")
        .join("STATE.md");
    let Ok(raw) = std::fs::read_to_string(&state_file) else {
        return String::new();
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    // Keep handoff compact and single-purpose: full STATE.md stays on disk and
    // is loaded by the engine's normal memory layer on the next turn.
    let mut lines = Vec::new();
    let mut chars_used = 0usize;
    for line in trimmed.lines() {
        let l = line.trim();
        if l.is_empty() {
            continue;
        }
        let len = l.chars().count();
        if chars_used + len > 900 && !lines.is_empty() {
            lines.push("…".to_owned());
            break;
        }
        lines.push(l.to_owned());
        chars_used += len + 1;
    }
    lines.join("\n")
}

async fn gather_continuity_snapshot(
    routes: &NativeRoutes,
    owner_id: i64,
    conv_id: &str,
    project_path: &str,
    prev_floor_ordinal: Option<i64>,
) -> Result<ContinuitySnapshot, RouteStorageError> {
    let owner_prefix = format!("{owner_id}:");

    let board_fut = async {
        if project_path.is_empty() {
            return Vec::new();
        }
        let Ok(Some(head)) = read_progress_head(routes, owner_id, project_path, conv_id).await
        else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let tasks = head
            .get("board")
            .and_then(|b| b.get("tasks"))
            .or_else(|| head.get("tasks"))
            .and_then(Value::as_array);
        if let Some(items) = tasks {
            for item in items {
                let Some(obj) = item.as_object() else {
                    continue;
                };
                let status = obj
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("pending");
                if is_terminal_board_status(status) {
                    continue;
                }
                let title = obj
                    .get("title")
                    .or_else(|| obj.get("name"))
                    .or_else(|| obj.get("summary"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("Task");
                let mut entry = Map::new();
                if let Some(id) = obj
                    .get("taskKey")
                    .or_else(|| obj.get("id"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    entry.insert("id".to_owned(), Value::String(id.to_owned()));
                }
                entry.insert(
                    "title".to_owned(),
                    Value::String(truncate_preview(title, 140)),
                );
                entry.insert("status".to_owned(), Value::String(status.to_owned()));
                if let Some(detail) = obj
                    .get("detail")
                    .or_else(|| obj.get("note"))
                    .or_else(|| obj.get("nextAction"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    entry.insert(
                        "detail".to_owned(),
                        Value::String(truncate_preview(detail, 180)),
                    );
                }
                out.push(Value::Object(entry));
            }
        }
        out
    };

    let workers_fut = async {
        let Ok(rows) =
            list_namespace_records(routes, owner_id, WORKER_ASSIGNMENT_NAMESPACE, &owner_prefix)
                .await
        else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for row in rows {
            let Some(val) = row.get("value").and_then(Value::as_object) else {
                continue;
            };
            let parent_matches = val
                .get("parentConversationId")
                .or_else(|| val.get("coordinatorId"))
                .and_then(Value::as_str)
                == Some(conv_id);
            if !parent_matches {
                continue;
            }
            let status = val
                .get("status")
                .or_else(|| val.get("state"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if !is_active_worker_status(status) {
                continue;
            }
            let title = val
                .get("title")
                .or_else(|| val.get("summary"))
                .or_else(|| val.get("objective"))
                .or_else(|| val.get("workerConversationId"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("Worker");
            let mut entry = Map::new();
            if let Some(id) = val
                .get("workerConversationId")
                .or_else(|| val.get("assignmentId"))
                .or_else(|| val.get("taskKey"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                entry.insert("id".to_owned(), Value::String(id.to_owned()));
            }
            entry.insert(
                "title".to_owned(),
                Value::String(truncate_preview(title, 140)),
            );
            entry.insert("status".to_owned(), Value::String(status.to_owned()));
            if let Some(task_key) = val
                .get("taskKey")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                entry.insert("detail".to_owned(), Value::String(task_key.to_owned()));
            }
            out.push(Value::Object(entry));
        }
        out
    };

    let questions_fut = async {
        let Ok(rows) =
            list_namespace_records(routes, owner_id, QUESTIONS_NAMESPACE, &owner_prefix).await
        else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for row in rows {
            let Some(val) = row.get("value").and_then(Value::as_object) else {
                continue;
            };
            if !is_proactive_question_open(val) {
                continue;
            }
            let cid = val
                .get("coordinatorId")
                .or_else(|| val.get("conversationId"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if cid != conv_id {
                continue;
            }
            let title = val
                .get("question")
                .or_else(|| val.get("summary"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("Pending question");
            let mut entry = Map::new();
            if let Some(id) = val
                .get("guidanceId")
                .or_else(|| val.get("questionId"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                entry.insert("id".to_owned(), Value::String(id.to_owned()));
            }
            entry.insert(
                "title".to_owned(),
                Value::String(truncate_preview(title, 160)),
            );
            entry.insert("status".to_owned(), Value::String("open".to_owned()));
            out.push(Value::Object(entry));
        }
        out
    };

    let deliverables_fut = async {
        let mut cache_payload = Map::new();
        cache_payload.insert(
            "namespace".to_owned(),
            Value::String(DELIVERABLES_CACHE_NAMESPACE.to_owned()),
        );
        cache_payload.insert(
            "key".to_owned(),
            Value::String(format!("{owner_id}:{conv_id}")),
        );
        let cached_count = routes
            .query("record.get", cache_payload)
            .await
            .ok()
            .and_then(|row| {
                row.pointer("/value/facts/items")
                    .and_then(Value::as_array)
                    .map(Vec::len)
            })
            .unwrap_or(0);
        let mut art_payload = Map::new();
        art_payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
        art_payload.insert("user_id".to_owned(), Value::from(owner_id));
        let art_count = routes
            .query("artifact.list", art_payload)
            .await
            .ok()
            .and_then(|val| match val {
                Value::Array(arr) => Some(arr.len()),
                Value::Object(obj) => obj
                    .get("artifacts")
                    .or_else(|| obj.get("items"))
                    .and_then(Value::as_array)
                    .map(Vec::len),
                _ => None,
            })
            .unwrap_or(0);
        cached_count.max(art_count)
    };

    let queue_fut = async {
        let mut q_payload = Map::new();
        q_payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
        q_payload.insert("user_id".to_owned(), Value::from(owner_id));
        q_payload.insert("mode".to_owned(), Value::String("preview".to_owned()));
        let Ok(Value::Array(rows)) = routes.query("queue.list", q_payload).await else {
            return 0usize;
        };
        rows.iter()
            .filter(|row| {
                row.get("attemptId")
                    .and_then(Value::as_str)
                    .is_none_or(|s| s.trim().is_empty())
            })
            .count()
    };

    let turns_fut = load_recent_main_turns(routes, owner_id, conv_id);

    let (
        open_tasks,
        active_workers,
        open_questions,
        deliverables_count,
        pending_queue_count,
        turns_res,
    ) = tokio::join!(
        board_fut,
        workers_fut,
        questions_fut,
        deliverables_fut,
        queue_fut,
        turns_fut
    );

    let (recent_turns, total_main_turns) = turns_res?;
    let last_turn = recent_turns.last();
    let last_main_ordinal = last_turn.and_then(|t| t.get("ordinal").and_then(Value::as_i64));
    let last_turn_is_boundary = last_turn.and_then(|t| t.get("kind").and_then(Value::as_str))
        == Some(SESSION_BOUNDARY_KIND);
    let last_turn_boundary_mode = last_turn
        .filter(|_| last_turn_is_boundary)
        .and_then(|t| t.pointer("/projection/sessionBoundary/mode"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let has_live_turn = recent_turns.iter().any(|t| {
        matches!(
            t.get("status").and_then(Value::as_str),
            Some("pending" | "running")
        )
    });

    // Build deterministic compact tail intent from the latest human/assistant
    // turns since the previous session boundary (if any).
    let min_ord = prev_floor_ordinal.unwrap_or(0);
    let mut intent_entries: Vec<String> = Vec::new();
    for turn in recent_turns.iter().rev() {
        let ord = turn.get("ordinal").and_then(Value::as_i64).unwrap_or(-1);
        if ord < min_ord {
            break;
        }
        let kind = turn.get("kind").and_then(Value::as_str).unwrap_or("");
        if kind == SESSION_BOUNDARY_KIND || tofu_contracts::coordinator_report::is_report_turn(turn)
        {
            continue;
        }
        let actor = turn.get("actor").and_then(Value::as_str).unwrap_or("");
        if !matches!(actor, "human" | "assistant") {
            continue;
        }
        let content = turn
            .pointer("/projection/content")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if content.is_empty() {
            continue;
        }
        let prefix = if actor == "human" { "User" } else { "Lead" };
        intent_entries.push(format!("{prefix}: {}", truncate_preview(content, 220)));
        if intent_entries.len() >= 4 {
            break;
        }
    }
    intent_entries.reverse();

    let state_brief = read_state_md_brief(project_path);

    Ok(ContinuitySnapshot {
        open_tasks,
        active_workers,
        open_questions,
        deliverables_count,
        pending_queue_count,
        state_brief,
        recent_intent: intent_entries,
        total_main_turns,
        last_main_ordinal,
        last_turn_is_boundary,
        last_turn_boundary_mode,
        has_live_turn,
    })
}

async fn is_watchdog_conversation(
    routes: &NativeRoutes,
    owner_id: i64,
    conv_id: &str,
    project_path: &str,
) -> bool {
    let watchdog_dir = watchdog_home_location(routes, owner_id);
    if !project_path.is_empty()
        && crate::routes::normalize_project_path(project_path) == watchdog_dir
    {
        return true;
    }
    if let Ok(binding) = read_coordination_binding(routes, owner_id, &watchdog_dir).await {
        if binding.conversation_id == conv_id && !conv_id.is_empty() {
            return true;
        }
    }
    false
}

fn build_boundary_summary(mode: &str, snap: &ContinuitySnapshot) -> String {
    if mode == "blank" {
        return "Fresh session started without carrying prior chat prose; background tasks, board, and deliverables remain intact.".to_owned();
    }
    let mut parts = Vec::new();
    if !snap.open_tasks.is_empty() {
        parts.push(format!("{} open task(s)", snap.open_tasks.len()));
    }
    if !snap.active_workers.is_empty() {
        parts.push(format!("{} active worker(s)", snap.active_workers.len()));
    }
    if !snap.open_questions.is_empty() {
        parts.push(format!("{} open question(s)", snap.open_questions.len()));
    }
    if snap.deliverables_count > 0 {
        parts.push(format!("{} deliverable(s)", snap.deliverables_count));
    }
    if parts.is_empty() {
        "Fresh session started with continuity handoff; earlier history remains archived on demand."
            .to_owned()
    } else {
        format!("Fresh session started · carrying {}", parts.join(", "))
    }
}

async fn clear_ephemeral_session_caches(
    routes: &NativeRoutes,
    owner_id: i64,
    conv_id: &str,
    epoch: i64,
) {
    let disclosure_key = format!("u{owner_id}:{conv_id}");
    let mut del_disclosure = Map::new();
    del_disclosure.insert(
        "namespace".to_owned(),
        Value::String(TOOL_DISCLOSURE_NAMESPACE.to_owned()),
    );
    del_disclosure.insert("key".to_owned(), Value::String(disclosure_key.clone()));
    let cmd_id = crate::routes::wire_helpers::bounded_receipt_command_id(
        "session-clear-disclosure",
        owner_id,
        format!("session-clear-disclosure:{owner_id}:{conv_id}:{epoch}"),
        &[conv_id],
    );
    let _ = routes
        .command("record.delete", del_disclosure, Some(cmd_id))
        .await;

    let layer1_prefix = format!("u{owner_id}:{conv_id}:");
    if let Ok(rows) = list_namespace_records(
        routes,
        owner_id,
        LAYER1_PREFIX_SNAPSHOT_NAMESPACE,
        &layer1_prefix,
    )
    .await
    {
        for row in rows {
            let Some(key) = row.get("key").and_then(Value::as_str) else {
                continue;
            };
            let mut del = Map::new();
            del.insert(
                "namespace".to_owned(),
                Value::String(LAYER1_PREFIX_SNAPSHOT_NAMESPACE.to_owned()),
            );
            del.insert("key".to_owned(), Value::String(key.to_owned()));
            let l1_cmd_id = crate::routes::wire_helpers::bounded_receipt_command_id(
                "session-clear-layer1",
                owner_id,
                format!("session-clear-layer1:{owner_id}:{conv_id}:{epoch}:{key}"),
                &[conv_id, key],
            );
            let _ = routes.command("record.delete", del, Some(l1_cmd_id)).await;
        }
    }
}

pub(super) async fn handle_clear_session(
    routes: &NativeRoutes,
    conv_id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };

    let parsed = if body.is_empty() {
        Map::new()
    } else {
        match parse_json_body(
            body,
            headers,
            false,
            false,
            Some(&["mode", "prunePendingQueue", "dryRun"]),
        ) {
            Ok(map) => map,
            Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
        }
    };

    let mode = match parsed.get("mode") {
        None | Some(Value::Null) => "handoff",
        Some(Value::String(s)) if matches!(s.trim(), "handoff" | "blank") => {
            if s.trim() == "blank" {
                "blank"
            } else {
                "handoff"
            }
        }
        Some(_) => {
            return Some(v4_bad_request(
                method,
                "'mode' must be 'handoff' or 'blank'",
                path,
                request_id,
            ));
        }
    };
    let prune_pending_queue = match optional_bool(&parsed, "prunePendingQueue", false) {
        Ok(v) => v,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let dry_run = match optional_bool(&parsed, "dryRun", false) {
        Ok(v) => v,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };

    let mut conv_payload = Map::new();
    conv_payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
    conv_payload.insert("user_id".to_owned(), Value::from(owner_id));
    conv_payload.insert("derive_messages".to_owned(), Value::Bool(false));
    let conv_val = match routes.query("conversation.get", conv_payload).await {
        Ok(v) => v,
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };
    let Some(conv_obj) = conv_val.as_object() else {
        return Some(v4_not_found(
            method,
            "Conversation not found",
            path,
            request_id,
        ));
    };
    let raw_settings = conv_obj
        .get("settings")
        .or_else(|| conv_obj.get("metadata").and_then(|m| m.get("settings")));
    let project_path = raw_settings
        .and_then(Value::as_object)
        .and_then(|s| s.get("projectPath"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();

    if is_watchdog_conversation(routes, owner_id, conv_id, &project_path).await {
        return Some(v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "watchdog_conversation_protected",
            "Watchdog monitor conversations cannot be cleared manually",
            path,
            request_id,
        ));
    }

    let prev_boundary = extract_boundary_from_settings(raw_settings);
    let prev_epoch = prev_boundary.as_ref().map(|b| b.epoch).unwrap_or(0);
    let prev_floor = prev_boundary.as_ref().map(|b| b.floor_ordinal);
    let prev_compaction_epoch = raw_settings
        .and_then(Value::as_object)
        .and_then(|s| s.get("_compactionEpoch"))
        .and_then(Value::as_i64)
        .unwrap_or(0);

    let (active_job, snapshot_res) = tokio::join!(
        conversation_has_active_worker_job(routes, owner_id, conv_id),
        gather_continuity_snapshot(routes, owner_id, conv_id, &project_path, prev_floor),
    );
    let snap = match snapshot_res {
        Ok(s) => s,
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };
    let busy = active_job || snap.has_live_turn;

    let preserved_json = json!({
        "openTasks": snap.open_tasks.len(),
        "activeWorkers": snap.active_workers.len(),
        "openQuestions": snap.open_questions.len(),
        "deliverables": snap.deliverables_count,
        "pendingQueue": snap.pending_queue_count,
    });

    let already_clear = snap.total_main_turns == 0
        || (snap.last_turn_is_boundary && snap.last_turn_boundary_mode.as_deref() == Some(mode));

    let current_floor = prev_floor.unwrap_or(0);
    let projected_next_floor = snap.last_main_ordinal.map(|o| o + 1).unwrap_or(0);
    let archived_turn_count = snap.total_main_turns.max(0);

    if dry_run {
        return Some(v4_json_response(
            method,
            StatusCode::OK,
            &json!({
                "conversationId": conv_id,
                "dryRun": true,
                "mode": mode,
                "epoch": prev_epoch,
                "floorOrdinal": current_floor,
                "archivedTurnCount": archived_turn_count,
                "clearedQueueCount": 0,
                "busy": busy,
                "alreadyClear": already_clear,
                "preserved": preserved_json,
            }),
            request_id,
        ));
    }

    if busy {
        return Some(v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "conversation_busy",
            "Conversation has an active reply in progress; stop or wait for it to finish before clearing",
            path,
            request_id,
        ));
    }

    if already_clear {
        let mut resp = json!({
            "conversationId": conv_id,
            "dryRun": false,
            "mode": mode,
            "epoch": prev_epoch,
            "floorOrdinal": current_floor,
            "archivedTurnCount": prev_boundary.as_ref().map(|b| b.archived_turn_count).unwrap_or(archived_turn_count),
            "clearedQueueCount": 0,
            "busy": false,
            "alreadyClear": true,
            "preserved": preserved_json,
        });
        if let Some(tid) = prev_boundary
            .as_ref()
            .and_then(|b| b.boundary_turn_id.as_deref())
        {
            resp["boundaryTurnId"] = Value::String(tid.to_owned());
        }
        return Some(v4_json_response(method, StatusCode::OK, &resp, request_id));
    }

    let now_ms = now_millis();
    let next_epoch = prev_epoch + 1;
    let summary = build_boundary_summary(mode, &snap);

    let mut boundary_doc = Map::new();
    boundary_doc.insert(
        "blockId".to_owned(),
        Value::String("session-boundary".to_owned()),
    );
    boundary_doc.insert("epoch".to_owned(), Value::from(next_epoch));
    boundary_doc.insert("mode".to_owned(), Value::String(mode.to_owned()));
    boundary_doc.insert("clearedAt".to_owned(), Value::from(now_ms));
    boundary_doc.insert("floorOrdinal".to_owned(), Value::from(projected_next_floor));
    boundary_doc.insert(
        "archivedTurnCount".to_owned(),
        Value::from(archived_turn_count),
    );
    boundary_doc.insert("summary".to_owned(), Value::String(summary));
    if mode == "handoff" {
        let mut handoff = Map::new();
        if !snap.open_tasks.is_empty() {
            handoff.insert("openTasks".to_owned(), Value::Array(snap.open_tasks));
        }
        if !snap.active_workers.is_empty() {
            handoff.insert(
                "activeWorkers".to_owned(),
                Value::Array(snap.active_workers),
            );
        }
        if !snap.open_questions.is_empty() {
            handoff.insert(
                "openQuestions".to_owned(),
                Value::Array(snap.open_questions),
            );
        }
        handoff.insert(
            "deliverablesCount".to_owned(),
            Value::from(snap.deliverables_count as i64),
        );
        if !snap.state_brief.is_empty() {
            handoff.insert("stateBrief".to_owned(), Value::String(snap.state_brief));
        }
        if !snap.recent_intent.is_empty() {
            handoff.insert(
                "recentIntent".to_owned(),
                Value::Array(snap.recent_intent.into_iter().map(Value::String).collect()),
            );
        }
        boundary_doc.insert("handoff".to_owned(), Value::Object(handoff));
    }

    let projection = json!({
        "content": "",
        "segments": [],
        "sessionBoundary": Value::Object(boundary_doc),
    });

    let append_cmd_id = http_idempotency_command_id(
        "conversation.session_clear",
        owner_id,
        conv_id,
        headers,
        request_id,
    );
    let boundary_turn_id = format!("sb_{}", &sha256_hex_bytes(append_cmd_id.as_bytes())[..24]);

    let mut append_payload = Map::new();
    append_payload.insert(
        "conversation_id".to_owned(),
        Value::String(conv_id.to_owned()),
    );
    append_payload.insert("user_id".to_owned(), Value::from(owner_id));
    append_payload.insert(
        "command_id".to_owned(),
        Value::String(append_cmd_id.clone()),
    );
    append_payload.insert(
        "turn_id".to_owned(),
        Value::String(boundary_turn_id.clone()),
    );
    append_payload.insert("actor".to_owned(), Value::String("assistant".to_owned()));
    append_payload.insert(
        "kind".to_owned(),
        Value::String(SESSION_BOUNDARY_KIND.to_owned()),
    );
    append_payload.insert("status".to_owned(), Value::String("completed".to_owned()));
    append_payload.insert("lane_id".to_owned(), Value::String("main".to_owned()));
    append_payload.insert("run_id".to_owned(), Value::String(String::new()));
    append_payload.insert("projection".to_owned(), projection);
    append_payload.insert(
        "settlement".to_owned(),
        json!({
            "outcome": "completed",
            "cause": "session_clear",
            "resumeOptions": [],
        }),
    );
    append_payload.insert("created_at".to_owned(), Value::from(now_ms));

    let mut append_result = match routes
        .command(
            "turn.append_settled",
            append_payload,
            Some(append_cmd_id.clone()),
        )
        .await
    {
        Ok(val) => val,
        Err(err) => {
            return Some(v4_storage_problem(method, &err, path, request_id, true));
        }
    };

    let committed_turn_id = append_result
        .pointer("/turn/turnId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(&boundary_turn_id)
        .to_owned();
    let committed_floor = append_result
        .pointer("/turn/ordinal")
        .and_then(Value::as_i64)
        .unwrap_or(projected_next_floor);
    let committed_rev = append_result
        .get("conversationRevision")
        .and_then(Value::as_i64);

    if let Some(turn) = append_result.get_mut("turn") {
        adapt_turn_read(turn);
        normalize_public_turn(turn);
    }

    let mut settings_payload = Map::new();
    settings_payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
    settings_payload.insert("user_id".to_owned(), Value::from(owner_id));
    settings_payload.insert(
        "updates".to_owned(),
        json!({
            SESSION_BOUNDARY_SETTING_KEY: {
                "epoch": next_epoch,
                "floorOrdinal": committed_floor,
                "archivedTurnCount": archived_turn_count,
                "mode": mode,
                "boundaryTurnId": committed_turn_id,
                "clearedAt": now_ms,
            },
            "_compactionEpoch": prev_compaction_epoch + 1,
        }),
    );
    let settings_cmd_id = http_idempotency_command_id(
        "conversation.session_clear.settings",
        owner_id,
        conv_id,
        headers,
        request_id,
    );
    if let Err(err) = routes
        .command(
            "conversation.settings.update",
            settings_payload,
            Some(settings_cmd_id),
        )
        .await
    {
        return Some(v4_storage_problem(method, &err, path, request_id, true));
    }

    clear_ephemeral_session_caches(routes, owner_id, conv_id, next_epoch).await;

    let cleared_queue_count = if prune_pending_queue {
        clear_pending_queue_items(routes, owner_id, conv_id)
            .await
            .map(|(removed, _)| removed)
            .unwrap_or(0)
    } else {
        0
    };

    routes.notify_conv_changed(owner_id, conv_id, committed_rev, false);

    let mut resp = json!({
        "conversationId": conv_id,
        "dryRun": false,
        "mode": mode,
        "epoch": next_epoch,
        "floorOrdinal": committed_floor,
        "archivedTurnCount": archived_turn_count,
        "boundaryTurnId": committed_turn_id,
        "clearedQueueCount": cleared_queue_count,
        "busy": false,
        "alreadyClear": false,
        "preserved": preserved_json,
    });
    if let Some(turn) = append_result.get("turn") {
        resp["turn"] = turn.clone();
    }
    Some(v4_json_response(method, StatusCode::OK, &resp, request_id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::ApiStoragePort;
    use http_body_util::BodyExt;
    use std::sync::{Arc, Mutex};

    struct ClearMockStore {
        conv: Value,
        active_jobs: Value,
        recent_turns: Vec<Value>,
        total_turns: i64,
        board_head: Value,
        workers: Vec<Value>,
        questions: Vec<Value>,
        queue_rows: Vec<Value>,
        layer1_rows: Vec<Value>,
        commands: Mutex<Vec<(String, Map<String, Value>, Option<String>)>>,
    }

    impl Default for ClearMockStore {
        fn default() -> Self {
            Self {
                conv: json!({
                    "id": "conv-lead-1",
                    "metadata": {
                        "settings": {
                            "projectPath": "/tmp/demo-proj",
                            "model": "test-model",
                        }
                    }
                }),
                active_jobs: json!([]),
                recent_turns: vec![
                    json!({
                        "turnId": "t-0",
                        "laneId": "main",
                        "ordinal": 0,
                        "actor": "human",
                        "kind": "input",
                        "status": "completed",
                        "projection": { "content": "Review all ACL papers" },
                    }),
                    json!({
                        "turnId": "t-1",
                        "laneId": "main",
                        "ordinal": 1,
                        "actor": "assistant",
                        "kind": "reply",
                        "status": "completed",
                        "projection": { "content": "Dispatched evaluation workers." },
                    }),
                ],
                total_turns: 2,
                board_head: json!({
                    "value": {
                        "scope": {
                            "owner": 7,
                            "projectPath": "/tmp/demo-proj",
                            "coordinatorId": "conv-lead-1",
                        },
                        "board": {
                            "tasks": [
                                { "taskKey": "acl-eval", "title": "Run ACL evals", "status": "in_progress" },
                                { "taskKey": "done-1", "title": "Old done", "status": "completed" }
                            ]
                        }
                    }
                }),
                workers: vec![json!({
                    "key": "7:w-1",
                    "value": {
                        "parentConversationId": "conv-lead-1",
                        "workerConversationId": "worker-conv-1",
                        "title": "Eval runner",
                        "status": "running",
                        "taskKey": "acl-eval",
                    }
                })],
                questions: vec![json!({
                    "key": "7:q-1",
                    "value": {
                        "owner": 7,
                        "coordinatorId": "conv-lead-1",
                        "guidanceId": "g-1",
                        "question": "Approve cluster budget?",
                        "status": "open",
                    }
                })],
                queue_rows: vec![json!({
                    "queueId": "q-pending-1",
                    "rowInstanceId": "inst-1",
                    "text": "stale follow-up",
                })],
                layer1_rows: vec![json!({
                    "key": "u7:conv-lead-1:pfull",
                    "value": { "context": "stale layer1" }
                })],
                commands: Mutex::new(Vec::new()),
            }
        }
    }

    impl ApiStoragePort for ClearMockStore {
        fn query(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            match operation {
                "conversation.get" => Ok(self.conv.clone()),
                "worker_job.active.list" => Ok(self.active_jobs.clone()),
                "turn.sync.page" => Ok(json!({
                    "syncSequence": 5,
                    "turns": self.recent_turns,
                    "totalTurns": self.total_turns,
                    "hasMore": false,
                    "laneId": "main",
                })),
                "record.get" => {
                    let ns = payload
                        .get("namespace")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if ns == "project.coordinator.progress.v1" {
                        Ok(self.board_head.clone())
                    } else if ns == DELIVERABLES_CACHE_NAMESPACE {
                        Ok(
                            json!({ "value": { "facts": { "items": [{ "id": "d1" }, { "id": "d2" }] } } }),
                        )
                    } else {
                        Ok(Value::Null)
                    }
                }
                "record.list" => {
                    let ns = payload
                        .get("namespace")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let rows = if ns == WORKER_ASSIGNMENT_NAMESPACE {
                        self.workers.clone()
                    } else if ns == QUESTIONS_NAMESPACE {
                        self.questions.clone()
                    } else if ns == LAYER1_PREFIX_SNAPSHOT_NAMESPACE {
                        self.layer1_rows.clone()
                    } else {
                        Vec::new()
                    };
                    Ok(Value::Array(rows))
                }
                "artifact.list" => Ok(json!([])),
                "queue.list" => Ok(Value::Array(self.queue_rows.clone())),
                _ => Ok(Value::Null),
            }
        }

        fn command(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
            command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            self.commands.lock().unwrap().push((
                operation.to_owned(),
                payload.clone(),
                command_id.map(str::to_owned),
            ));
            match operation {
                "turn.append_settled" => Ok(json!({
                    "conversationRevision": 11,
                    "turn": {
                        "turnId": payload.get("turn_id").cloned().unwrap_or_else(|| json!("sb_1")),
                        "conversationId": "conv-lead-1",
                        "laneId": "main",
                        "ordinal": self.total_turns,
                        "actor": "assistant",
                        "kind": "session_boundary",
                        "status": "completed",
                        "projection": payload.get("projection").cloned().unwrap_or_else(|| json!({})),
                        "settlement": payload.get("settlement").cloned().unwrap_or_else(|| json!({})),
                        "createdAt": 1735200000000_i64,
                        "updatedAt": 1735200000000_i64,
                        "projectionRevision": 1,
                    }
                })),
                "conversation.settings.update" => Ok(json!({ "applied": true })),
                "record.delete" => Ok(json!({ "deleted": true })),
                "queue.remove" => Ok(json!({ "removed": true })),
                _ => Ok(json!({ "ok": true })),
            }
        }
    }

    fn owner_principal(owner_id: i64) -> AuthContext {
        AuthContext {
            key_id: "k-clear".to_owned(),
            name: "clear-user".to_owned(),
            scopes: BTreeSet::from(["conversations".to_owned()]),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(owner_id),
            account_user_id: String::new(),
            tenant_id: None,
        }
    }

    async fn read_json(resp: Response<BoxBody>) -> (StatusCode, Value) {
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let body = serde_json::from_slice(&bytes).unwrap();
        (status, body)
    }

    #[tokio::test]
    async fn clear_session_dry_run_reports_live_counts_without_mutating_storage() {
        let store = Arc::new(ClearMockStore::default());
        let routes = NativeRoutes::with_store(store.clone());
        let principal = owner_principal(7);
        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::CONTENT_TYPE,
            "application/json".parse().unwrap(),
        );

        let resp = handle_clear_session(
            &routes,
            "conv-lead-1",
            &Method::POST,
            "/api/v4/conversations/conv-lead-1/clear-session",
            &headers,
            br#"{"dryRun":true}"#,
            Some(&principal),
            "req-dry",
        )
        .await
        .expect("response");
        let (status, body) = read_json(resp).await;
        assert_eq!(status, StatusCode::OK, "body={body}");
        assert_eq!(body["data"]["dryRun"], json!(true));
        assert_eq!(body["data"]["archivedTurnCount"], json!(2));
        assert_eq!(body["data"]["busy"], json!(false));
        assert_eq!(body["data"]["preserved"]["openTasks"], json!(1));
        assert_eq!(body["data"]["preserved"]["activeWorkers"], json!(1));
        assert_eq!(body["data"]["preserved"]["openQuestions"], json!(1));
        assert_eq!(body["data"]["preserved"]["deliverables"], json!(2));
        assert_eq!(body["data"]["preserved"]["pendingQueue"], json!(1));
        assert!(store.commands.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn clear_session_refuses_when_conversation_busy_but_allows_active_child_workers() {
        let busy_store = ClearMockStore {
            active_jobs: json!([{ "userId": 7, "conversationId": "conv-lead-1" }]),
            ..ClearMockStore::default()
        };
        let routes = NativeRoutes::with_store(Arc::new(busy_store));
        let principal = owner_principal(7);
        let headers = HeaderMap::new();

        let resp = handle_clear_session(
            &routes,
            "conv-lead-1",
            &Method::POST,
            "/api/v4/conversations/conv-lead-1/clear-session",
            &headers,
            b"{}",
            Some(&principal),
            "req-busy",
        )
        .await
        .expect("response");
        let (status, body) = read_json(resp).await;
        assert_eq!(status, StatusCode::CONFLICT, "body={body}");
        assert_eq!(body["code"], json!("conversation_busy"));

        // Child worker active, parent conversation idle -> MUST succeed.
        let idle_parent_store = Arc::new(ClearMockStore::default());
        let routes_ok = NativeRoutes::with_store(idle_parent_store.clone());
        let mut h = HeaderMap::new();
        h.insert(
            http::header::CONTENT_TYPE,
            "application/json".parse().unwrap(),
        );
        h.insert("idempotency-key", "clear-key-1".parse().unwrap());
        let resp_ok = handle_clear_session(
            &routes_ok,
            "conv-lead-1",
            &Method::POST,
            "/api/v4/conversations/conv-lead-1/clear-session",
            &h,
            br#"{"mode":"handoff","prunePendingQueue":true}"#,
            Some(&principal),
            "req-commit",
        )
        .await
        .expect("response");
        let (status_ok, body_ok) = read_json(resp_ok).await;
        assert_eq!(status_ok, StatusCode::OK, "body={body_ok}");
        assert_eq!(body_ok["data"]["epoch"], json!(1));
        assert_eq!(body_ok["data"]["floorOrdinal"], json!(2));
        assert_eq!(body_ok["data"]["clearedQueueCount"], json!(1));
        assert_eq!(body_ok["data"]["preserved"]["activeWorkers"], json!(1));

        let cmds = idle_parent_store.commands.lock().unwrap();
        let ops: Vec<&str> = cmds.iter().map(|(op, _, _)| op.as_str()).collect();
        assert!(ops.contains(&"turn.append_settled"));
        assert!(ops.contains(&"conversation.settings.update"));
        assert!(ops.contains(&"record.delete"));
        assert!(ops.contains(&"queue.remove"));
    }

    #[tokio::test]
    async fn clear_session_refuses_watchdog_conversation() {
        let routes_probe = NativeRoutes::with_store(Arc::new(ClearMockStore::default()));
        let wd_path = watchdog_home_location(&routes_probe, 7);
        let store = ClearMockStore {
            conv: json!({
                "id": "conv-wd",
                "metadata": { "settings": { "projectPath": wd_path } }
            }),
            ..ClearMockStore::default()
        };
        let routes = NativeRoutes::with_store(Arc::new(store));
        let principal = owner_principal(7);

        let resp = handle_clear_session(
            &routes,
            "conv-wd",
            &Method::POST,
            "/api/v4/conversations/conv-wd/clear-session",
            &HeaderMap::new(),
            b"{}",
            Some(&principal),
            "req-wd",
        )
        .await
        .expect("response");
        let (status, body) = read_json(resp).await;
        assert_eq!(status, StatusCode::CONFLICT, "body={body}");
        assert_eq!(body["code"], json!("watchdog_conversation_protected"));
    }

    #[test]
    fn sync_floor_slicing_drops_pre_floor_turns_and_anchors_history_window() {
        let raw_settings = json!({
            "_sessionBoundary": {
                "epoch": 1,
                "floorOrdinal": 2,
                "archivedTurnCount": 2,
                "mode": "handoff",
                "boundaryTurnId": "sb_2"
            }
        });
        let mut turns = vec![
            json!({"turnId": "t0", "laneId": "main", "ordinal": 0}),
            json!({"turnId": "b0", "laneId": "branch-1", "ordinal": 0, "parentTurnId": "t0"}),
            json!({"turnId": "t1", "laneId": "main", "ordinal": 1}),
            json!({"turnId": "sb_2", "laneId": "main", "ordinal": 2, "kind": "session_boundary"}),
            json!({"turnId": "t3", "laneId": "main", "ordinal": 3}),
            json!({"turnId": "b3", "laneId": "branch-2", "ordinal": 0, "parentTurnId": "t3"}),
        ];
        let mut attempts = vec![
            json!({"attemptId": "a0", "turnId": "t0"}),
            json!({"attemptId": "a3", "turnId": "t3"}),
        ];
        let mut window = None;

        let meta = apply_sync_session_boundary_floor(
            Some(&raw_settings),
            &mut turns,
            &mut attempts,
            &mut window,
        )
        .expect("boundary meta");

        assert_eq!(meta.epoch, 1);
        assert_eq!(meta.floor_ordinal, 2);
        let retained_ids: Vec<&str> = turns
            .iter()
            .filter_map(|t| t.get("turnId").and_then(Value::as_str))
            .collect();
        assert_eq!(retained_ids, vec!["sb_2", "t3", "b3"]);
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0]["attemptId"], json!("a3"));

        let win = window.expect("turnWindow anchored at floor");
        assert_eq!(win["laneId"], json!("main"));
        assert_eq!(win["hasMore"], json!(true));
        assert_eq!(win["nextBeforeOrdinal"], json!(2));
    }
}
