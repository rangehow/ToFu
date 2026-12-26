//! Canonical `session_boundary` Turn interpretation for engine turn bootstrap.
//!
//! When a user clears a conversation via `POST /api/v4/conversations/{id}/clear-session`,
//! storage appends a settled `session_boundary` Turn on `main` and atomically resets
//! Context Ledger frame 0. Every subsequent attempt stops history traversal at the
//! newest `session_boundary` Turn:
//! - `mode == "handoff"` emits a single grounded `Role::User` (`is_meta = true`)
//!   `<session_handoff>` message carrying authoritative open tasks, active workers,
//!   open questions, deliverables count, `STATE.md` brief, and compact recent intent.
//! - `mode == "blank"` omits pre-boundary history completely (`None`), starting a
//!   clean prompt window while all background tasks and project memory stay intact.

use serde_json::Value;

use crate::engine::types::{Message, Role};

pub(super) const SESSION_BOUNDARY_KIND: &str = "session_boundary";

pub(super) fn is_session_boundary_turn(turn: &Value) -> bool {
    turn.get("kind").and_then(Value::as_str) == Some(SESSION_BOUNDARY_KIND)
        || turn
            .pointer("/projection/sessionBoundary")
            .is_some_and(Value::is_object)
}

pub(super) fn try_hydrate(turn: &Value) -> Option<(Option<Message>, bool)> {
    is_session_boundary_turn(turn).then(|| (build_boundary_handoff_message(turn), true))
}

fn push_item_list(out: &mut String, heading: &str, items: &[Value]) {
    if items.is_empty() {
        return;
    }
    out.push_str("\n### ");
    out.push_str(heading);
    out.push('\n');
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let title = obj
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Item");
        let status = obj
            .get("status")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let id = obj
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let detail = obj
            .get("detail")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());

        out.push_str("- ");
        if let Some(st) = status {
            out.push('[');
            out.push_str(st);
            out.push_str("] ");
        }
        out.push_str(title);
        if let Some(id_str) = id {
            out.push_str(" (`");
            out.push_str(id_str);
            out.push_str("`)");
        }
        if let Some(d) = detail {
            out.push_str(" — ");
            out.push_str(d);
        }
        out.push('\n');
    }
}

/// Build the initial meta handoff message for a `session_boundary` Turn.
///
/// Returns `None` in `"blank"` mode so the new epoch begins with zero prior prose.
pub(super) fn build_boundary_handoff_message(turn: &Value) -> Option<Message> {
    let sb = turn
        .pointer("/projection/sessionBoundary")
        .and_then(Value::as_object)?;
    let mode = sb
        .get("mode")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("handoff");
    if mode == "blank" {
        return None;
    }

    let epoch = sb.get("epoch").and_then(Value::as_i64).unwrap_or(1);
    let floor_ordinal = sb.get("floorOrdinal").and_then(Value::as_i64).unwrap_or(0);
    let archived_turns = sb
        .get("archivedTurnCount")
        .and_then(Value::as_i64)
        .unwrap_or(floor_ordinal);

    let mut body = format!(
        "<session_handoff epoch=\"{epoch}\" floor_ordinal=\"{floor_ordinal}\" archived_turns=\"{archived_turns}\">\n\
         The owner cleared earlier chat history into a fresh session epoch. Earlier conversation turns are intentionally omitted from prompt context, while all background delegated Workers, Task Board items, Review Loops, Deliverables, Proactive Questions, Watches, and Project Memory remain live and authoritative.\n"
    );

    if let Some(handoff) = sb.get("handoff").and_then(Value::as_object) {
        if let Some(tasks) = handoff.get("openTasks").and_then(Value::as_array) {
            push_item_list(&mut body, "Open Task Board Items", tasks);
        }
        if let Some(workers) = handoff.get("activeWorkers").and_then(Value::as_array) {
            push_item_list(&mut body, "Active / Awaiting-Review Workers", workers);
        }
        if let Some(questions) = handoff.get("openQuestions").and_then(Value::as_array) {
            push_item_list(&mut body, "Open Proactive Questions", questions);
        }
        if let Some(deliv) = handoff
            .get("deliverablesCount")
            .and_then(Value::as_i64)
            .filter(|&n| n > 0)
        {
            body.push_str(&format!(
                "\n### Deliverables\n- {deliv} published deliverable(s) remain intact in the deliverables store.\n"
            ));
        }
        if let Some(state_brief) = handoff
            .get("stateBrief")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            body.push_str("\n### Project State Snapshot (.tofu/memory/STATE.md)\n");
            body.push_str(state_brief);
            body.push('\n');
        }
        if let Some(intent) = handoff
            .get("recentIntent")
            .and_then(Value::as_array)
            .filter(|arr| !arr.is_empty())
        {
            body.push_str("\n### Recent Pre-Clear Intent Anchor\n");
            for line in intent.iter().filter_map(Value::as_str) {
                let trimmed = line.trim();
                if !trimmed.is_empty() {
                    body.push_str("- ");
                    body.push_str(trimmed);
                    body.push('\n');
                }
            }
        }
    } else if let Some(summary) = sb
        .get("summary")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        body.push('\n');
        body.push_str(summary);
        body.push('\n');
    }

    body.push_str("</session_handoff>");

    let mut msg = Message::text(Role::User, body);
    msg.is_meta = true;
    Some(msg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn blank_mode_boundary_emits_no_handoff_message() {
        let turn = json!({
            "kind": "session_boundary",
            "actor": "assistant",
            "projection": {
                "content": "",
                "sessionBoundary": {
                    "blockId": "session-boundary",
                    "epoch": 2,
                    "mode": "blank",
                    "clearedAt": 1735200000000_i64,
                    "floorOrdinal": 12,
                    "archivedTurnCount": 12,
                }
            }
        });
        assert!(is_session_boundary_turn(&turn));
        assert!(build_boundary_handoff_message(&turn).is_none());
    }

    #[test]
    fn handoff_mode_boundary_emits_meta_user_message_with_live_continuity_state() {
        let turn = json!({
            "kind": "session_boundary",
            "actor": "assistant",
            "projection": {
                "content": "",
                "sessionBoundary": {
                    "blockId": "session-boundary",
                    "epoch": 1,
                    "mode": "handoff",
                    "clearedAt": 1735200000000_i64,
                    "floorOrdinal": 48,
                    "archivedTurnCount": 48,
                    "handoff": {
                        "openTasks": [
                            {"id": "t-1", "title": "Draft ACL experiments", "status": "in_progress"}
                        ],
                        "activeWorkers": [
                            {"id": "w-1", "title": "Eval runner", "status": "running", "detail": "t-1"}
                        ],
                        "openQuestions": [
                            {"id": "q-1", "title": "Approve GPU cluster?", "status": "open"}
                        ],
                        "deliverablesCount": 3,
                        "stateBrief": "Phase 2 benchmarks running.",
                        "recentIntent": ["User: Please finish table 2"]
                    }
                }
            }
        });
        assert!(is_session_boundary_turn(&turn));
        let msg = build_boundary_handoff_message(&turn).expect("handoff message");
        assert_eq!(msg.role, Role::User);
        assert!(msg.is_meta);
        assert!(msg
            .content
            .contains("<session_handoff epoch=\"1\" floor_ordinal=\"48\" archived_turns=\"48\">"));
        assert!(msg.content.contains("Draft ACL experiments"));
        assert!(msg.content.contains("Eval runner"));
        assert!(msg.content.contains("Approve GPU cluster?"));
        assert!(msg.content.contains("3 published deliverable(s)"));
        assert!(msg.content.contains("Phase 2 benchmarks running."));
        assert!(msg.content.contains("User: Please finish table 2"));
        assert!(msg.content.contains("</session_handoff>"));
    }
}
