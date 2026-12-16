//! Coordinator continuation context rendering, ownership projection,
//! subject extraction, wake replay elision (`coordinator_continuation`),
//! work evidence phase derivation (`coordinator_work_evidence`), and
//! progress evidence helpers (`coordinator_progress_evidence`).

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::text::{is_truthy, strict_i64};

pub const HEADER: &str = "\n\n[Continuation context: read now; evidence, not authority]\n";
const BOARD_HEADING: &str = "Open tasks on your board:";
const EMPTY_BOARD: &str = "Your board has no open task. The owner's request this continues (Turn ";
const QUESTIONS_HEADING: &str = "Your questions the owner has not answered:";
const WORKERS_HEADING: &str =
    "Worker states that need you (settled, cancelled and delivered ones are omitted):";
const REVIEW_LOOPS_HEADING: &str = "Pending independent reviews (visible after a restart; pass all pending loop_ids together in one poll or let settlement wake you; do not review its Workers yourself):";
const UNKNOWN_HEADING: &str =
    "Open board outcomes with unknown ownership (no verified active link; do not assume unowned):";
const ACTIVE_HEADING: &str =
    "Verified running or queued Worker links (board task key: assignment IDs; not completion):";
const STALE_IN_PROGRESS_HEADING: &str = "Stale in_progress board tasks whose linked Worker already ended (re-dispatch with board_task_keys, complete, or cancel):";
const DROPPED_HEADING: &str =
    "Open outcomes dropped from the board or known only from earlier requests; ownership unknown:";
const NO_WORKER: &str = "No Worker needs you now (get_project_workers lists every assignment).";
const UNREADABLE: &str = " could not be read now: ";
const IDLE_NOTE: &str = "(idle rows name no running Worker, dependency or concrete next action: start or dispatch one now, or give it a typed blocker.)";
const LIMIT_NOTE: &str = "(limit rows name an external resource that cannot be obtained now: they are not waits and need no dispatch; state what stays unverified and plan around it.)";

const LEGACY_HEADINGS: &[&str] = &[
    "Open outcomes with no running or queued Worker naming them (unowned; assign an owner now):",
    "Open outcomes dropped from the board with no running or queued Worker naming them:",
    "Open outcomes with no running or queued Worker naming them (unowned; dispatch what can start now, keep exact waits on the board):",
];

const DEAD_WORKER_PHASES: &[&str] = &["ended", "interrupted", "settled", "cancelled"];
const OPEN_STATUSES: &[&str] = &["pending", "in_progress"];
const STALLED_IN_PROGRESS_PHASES: &[&str] =
    &["ready_to_dispatch", "ended", "delivered", "orphaned"];
const SUMMARY_REFUSALS: &[&str] = &["summary_dispatch_failed", "summary_route_unavailable"];

const NON_ACTION_WORDS: &[&str] = &[
    "a", "an", "and", "as", "before", "continue", "follow", "handle", "it", "keep", "later",
    "monitor", "more", "need", "needs", "on", "ongoing", "proceed", "review", "same", "still",
    "stay", "the", "then", "this", "to", "up", "wait", "waiting", "work",
];

pub fn phase_line(phase: &str) -> Option<&'static str> {
    match phase {
        "running" => Some("running"),
        "needs_review" => Some("result to review (review_project_work)"),
        "held" => Some("delivery held"),
        "delivering" => Some("accepted, publishing"),
        "unpinned" => Some(
            "accepted result, no publication requested; workspace receipt is not final: inspect get_project_assignment before deciding whether publication is needed",
        ),
        "needs_decision" => Some(
            "a restart cut off a call of unknown effect: check it, then control_conversation",
        ),
        "interrupted" => Some("interrupted"),
        "on_hold" => Some(
            "held by you: control_conversation action=resume continues it, cancel_project_work ends it",
        ),
        "ended" => Some("ended"),
        _ => None,
    }
}

fn re_ascii_words() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[a-z']+").expect("valid"))
}

fn re_task_key_suffix() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r" \(task key [0-9a-f]{32}\)$").expect("valid"))
}

fn re_board_facts() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r" \(dispatched: .*\)$").expect("valid"))
}

fn re_task_item() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"^- \[[a-z_]+(?:, (?:idle|limit))?\] (?P<title>.*?)(?: \(due [^)\n]*\))?(?:: (?P<progress>.*))?$",
        )
        .expect("valid")
    })
}

fn re_question_item() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"^- (?P<question>.*?)(?: \(your default meanwhile: (?P<default>.*)\))? \[Turn [^\]\n]*\]$",
        )
        .expect("valid")
    })
}

fn re_worker_item() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        let alts = [
            "running",
            "needs_review",
            "held",
            "delivering",
            "unpinned",
            "needs_decision",
            "interrupted",
            "on_hold",
            "ended",
        ]
        .iter()
        .filter_map(|p| phase_line(p))
        .map(regex::escape)
        .collect::<Vec<_>>()
        .join("|");
        Regex::new(&format!(
            r"^- [^:\n]+: (?:{alts}) \u{{2014}} (?P<title>.*)$"
        ))
        .expect("valid")
    })
}

fn re_legacy_summary_refusal() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"^Automatic context compaction failed locally before provider dispatch \((?P<code>[a-z_]+)\); the prompt remains [\d,]+ tokens\. No main-provider request was sent\.$",
        )
        .expect("valid")
    })
}

pub fn source_identity(source: &Value) -> Option<Value> {
    let obj = source.as_object()?;
    if obj.contains_key("ownerDelegation") {
        return None;
    }
    let conv = obj
        .get("conversationId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?;
    let turn = obj
        .get("turnId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?;
    let fields: Vec<&str> = ["steerId", "guidanceId", "instructionId"]
        .into_iter()
        .filter(|k| obj.contains_key(*k))
        .collect();
    let excerpt = match obj.get("excerpt") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if !s.is_empty() => Some(s.as_str()),
        _ => return None,
    };
    if fields.is_empty() {
        return match excerpt {
            Some(ex) => Some(json!([conv, turn, "excerpt", ex])),
            None => Some(json!([conv, turn, null, null])),
        };
    }
    if fields.len() != 1 {
        return None;
    }
    let f = fields[0];
    let fval = obj
        .get(f)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?;
    let val = match excerpt {
        Some(ex) => format!("{fval}:{ex}"),
        None => fval.to_owned(),
    };
    Some(json!([conv, turn, f, val]))
}

pub fn outcome_ownership(
    tasks: &[Value],
    active: &Map<String, Value>,
    dropped: &[Value],
    routed: &HashSet<String>,
) -> Value {
    let mut act = Map::new();
    for task in tasks.iter().chain(dropped.iter()) {
        if task.get("historicalOnly").is_some_and(is_truthy) {
            continue;
        }
        if let Some(k) = task.get("key").and_then(Value::as_str) {
            if let Some(ids) = active.get(k) {
                act.insert(k.to_owned(), ids.clone());
            }
        }
    }
    let unknown: Vec<Value> = tasks
        .iter()
        .filter(|t| {
            let k = t.get("key").and_then(Value::as_str);
            k.is_none_or(|key| !active.contains_key(key) && !routed.contains(key))
        })
        .cloned()
        .collect();
    let dropped_out: Vec<Value> = dropped
        .iter()
        .filter(|t| {
            let k = t.get("key").and_then(Value::as_str);
            let not_routed = k.is_none_or(|key| !routed.contains(key));
            let hist_or_inactive = t.get("historicalOnly").is_some_and(is_truthy)
                || k.is_none_or(|key| !active.contains_key(key));
            not_routed && hist_or_inactive
        })
        .cloned()
        .collect();
    json!({
        "active": act,
        "unknown": unknown,
        "dropped": dropped_out,
    })
}

pub fn task_is_limit(task: &Value) -> bool {
    task.get("blocker")
        .and_then(Value::as_object)
        .is_some_and(|b| {
            b.get("kind").and_then(Value::as_str) == Some("needs_external_resource")
                && b.get("unavailable") == Some(&Value::Bool(true))
        })
}

pub fn blocker_wait(blocker: &Value) -> Option<String> {
    let obj = blocker.as_object()?;
    let kind = obj.get("kind").and_then(Value::as_str)?;
    match kind {
        "active_dispatch" => {
            let v = obj
                .get("assignmentId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())?;
            Some(format!("Worker {v} is running"))
        }
        "blocked_by_dependency" => {
            let v = obj
                .get("assignmentId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())?;
            let rev = obj
                .get("revision")
                .and_then(strict_i64)
                .filter(|&r| r >= 1)?;
            Some(format!("assignment {v} at revision {rev}"))
        }
        "needs_external_resource" => {
            if task_is_limit(&json!({"blocker": blocker})) {
                return None;
            }
            let res = obj
                .get("resource")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())?;
            let chk = obj
                .get("check")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())?;
            let mut text = format!("{res} (proved by: {chk})");
            if let Some(act) = obj
                .get("ownerAction")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                text.push_str(&format!("; you: {act}"));
            }
            Some(text)
        }
        "needs_owner_decision" => {
            let qid = obj
                .get("questionId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())?;
            let mut text = format!("your answer to {qid}");
            if let Some(q) = obj
                .get("question")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                text.push_str(&format!(": {q}"));
            }
            Some(text)
        }
        "next_action" => {
            let act = obj
                .get("action")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())?;
            Some(format!("next action: {act}"))
        }
        _ => None,
    }
}

pub fn generic_action(action: &str) -> bool {
    let lower = action.to_lowercase();
    let words: Vec<&str> = re_ascii_words()
        .find_iter(&lower)
        .map(|m| m.as_str())
        .collect();
    words.is_empty() || words.iter().all(|w| NON_ACTION_WORDS.contains(w))
}

pub fn row_is_idle(
    task: &Value,
    links: &[(String, String)],
    active_ids: &HashSet<String>,
    assignment_ids: Option<&HashSet<String>>,
    phases: Option<&HashMap<String, String>>,
    revisions: Option<&HashMap<String, Value>>,
) -> bool {
    let blocker = task.get("blocker").and_then(Value::as_object);
    let kind = blocker
        .and_then(|b| b.get("kind"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if kind == "blocked_by_dependency" {
        let (Some(ph), Some(aids)) = (phases, assignment_ids) else {
            return false;
        };
        let val = blocker
            .and_then(|b| b.get("assignmentId"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if !aids.contains(val) {
            return true;
        }
        if let Some(revs) = revisions {
            if revs.get(val) != blocker.and_then(|b| b.get("revision")) {
                return true;
            }
        }
        return ph.get(val).map(String::as_str) != Some("running");
    }
    if matches!(kind, "needs_external_resource" | "needs_owner_decision") {
        return false;
    }
    if kind == "next_action" {
        let act = blocker
            .and_then(|b| b.get("action"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if !generic_action(act) {
            return false;
        }
    }
    if kind == "active_dispatch" {
        let aid = blocker
            .and_then(|b| b.get("assignmentId"))
            .and_then(Value::as_str)
            .unwrap_or("");
        return !active_ids.contains(aid);
    }
    !links.iter().any(|(aid, _)| active_ids.contains(aid))
}

fn dead_dependency_note(
    blocker: &Map<String, Value>,
    assignment_ids: &HashSet<String>,
    phases: &HashMap<String, String>,
    revisions: &HashMap<String, Value>,
) -> Option<String> {
    let aid_val = blocker.get("assignmentId");
    let aid = aid_val.and_then(Value::as_str).unwrap_or("");
    let aid_disp = aid_val
        .map(crate::projection::value_to_py_str)
        .unwrap_or_else(|| "None".to_owned());
    if !assignment_ids.contains(aid) {
        return Some(format!(
            "dependency assignment {aid_disp} is not in this Coordinator binding"
        ));
    }
    let actual_rev = revisions.get(aid);
    let pinned_rev = blocker.get("revision");
    if actual_rev != pinned_rev {
        let a_str = actual_rev
            .map(crate::projection::value_to_py_str)
            .unwrap_or_else(|| "None".to_owned());
        let p_str = pinned_rev
            .map(crate::projection::value_to_py_str)
            .unwrap_or_else(|| "None".to_owned());
        return Some(format!(
            "dependency assignment {aid_disp} is at revision {a_str}, not the pinned revision {p_str}"
        ));
    }
    let phase = phases.get(aid).map(String::as_str);
    if phase == Some("running") {
        return None;
    }
    let label = phase
        .and_then(|p| phase_line(p).or(Some(p)))
        .unwrap_or("unknown");
    Some(format!("dependency assignment {aid_disp} is {label}"))
}

fn dead_dispatch_note(
    blocker: &Map<String, Value>,
    assignment_ids: Option<&HashSet<String>>,
    active_ids: &HashSet<String>,
    phases: Option<&HashMap<String, String>>,
) -> Option<String> {
    let aid = blocker
        .get("assignmentId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?;
    if active_ids.contains(aid) {
        return None;
    }
    if let Some(aids) = assignment_ids {
        if !aids.contains(aid) {
            return Some(format!("Worker {aid} is not in this Coordinator binding"));
        }
    }
    if let Some(phase) = phases.and_then(|m| m.get(aid)) {
        if !phase.is_empty() {
            let label = phase_line(phase).unwrap_or(phase.as_str());
            return Some(format!("Worker {aid} is {label}, not running"));
        }
    }
    Some(format!("Worker {aid} is no longer running"))
}

fn idle_turns_since_end(
    task: &Value,
    linked_ids: &[String],
    wake_times: Option<&[i64]>,
    ended_at: Option<&HashMap<String, i64>>,
) -> Option<usize> {
    let wakes = wake_times?;
    let max_stamp = ended_at.and_then(|map| {
        linked_ids
            .iter()
            .filter_map(|id| map.get(id).copied())
            .max()
    });
    let since = max_stamp.or_else(|| task.get("firstSeenAt").and_then(strict_i64));
    Some(
        wakes
            .iter()
            .filter(|&&at| since.is_none_or(|s| at >= s))
            .count(),
    )
}

fn task_key_suffix(task: &Value) -> String {
    if task.get("historicalOnly").is_some_and(is_truthy) {
        return String::new();
    }
    match task
        .get("key")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        Some(k) => format!(" (task key {k})"),
        None => String::new(),
    }
}

pub fn board_task_line(
    task: &Value,
    dispatched: Option<&HashMap<String, Vec<(String, String)>>>,
    assignment_ids: Option<&HashSet<String>>,
    active_ids: Option<&HashSet<String>>,
    wake_times: Option<&[i64]>,
    phases: Option<&HashMap<String, String>>,
    revisions: Option<&HashMap<String, Value>>,
    ended_at: Option<&HashMap<String, i64>>,
) -> String {
    let limit = task_is_limit(task);
    let status = task.get("status").and_then(Value::as_str).unwrap_or("");
    let title = task.get("title").and_then(Value::as_str).unwrap_or("");
    let mut line = format!("- [{status}{}] {title}", if limit { ", limit" } else { "" });
    if let Some(due) = task
        .get("due")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        line.push_str(&format!(" (due {due})"));
    }
    let known = dispatched.is_some();
    let task_key = task
        .get("key")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let empty_links: Vec<(String, String)> = Vec::new();
    let links: &[(String, String)] = match (dispatched, task_key) {
        (Some(d), Some(k)) => d.get(k).map(Vec::as_slice).unwrap_or(&empty_links),
        _ => &empty_links,
    };
    let empty_set: HashSet<String> = HashSet::new();
    let empty_rev: HashMap<String, Value> = HashMap::new();
    let active_ref = active_ids.unwrap_or(&empty_set);
    let blocker_val = task.get("blocker").cloned().unwrap_or(Value::Null);
    let blocker_obj = blocker_val.as_object();
    let kind = blocker_obj
        .and_then(|b| b.get("kind"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let wait = blocker_wait(&blocker_val);
    let dead_dispatch = if known && kind == "active_dispatch" {
        blocker_obj.and_then(|b| dead_dispatch_note(b, assignment_ids, active_ref, phases))
    } else {
        None
    };
    let dead_dependency = if known && kind == "blocked_by_dependency" {
        phases.zip(blocker_obj).and_then(|(phases, b)| {
            dead_dependency_note(
                b,
                assignment_ids.unwrap_or(&empty_set),
                phases,
                revisions.unwrap_or(&empty_rev),
            )
        })
    } else {
        None
    };
    let has_live = if !known {
        false
    } else {
        links.iter().any(|(aid, _)| active_ref.contains(aid))
            || (kind == "active_dispatch"
                && blocker_obj
                    .and_then(|b| b.get("assignmentId"))
                    .and_then(Value::as_str)
                    .is_some_and(|aid| active_ref.contains(aid)))
    };
    let assigned = if !known {
        None
    } else {
        let in_aids = kind == "active_dispatch"
            && blocker_obj
                .and_then(|b| b.get("assignmentId"))
                .and_then(Value::as_str)
                .is_some_and(|aid| assignment_ids.unwrap_or(&empty_set).contains(aid));
        Some(!links.is_empty() || in_aids)
    };
    let mut notes: Vec<String> = Vec::new();
    if limit {
        let res = blocker_obj
            .and_then(|b| b.get("resource"))
            .map(crate::projection::value_to_py_str)
            .unwrap_or_else(|| "None".to_owned());
        let lim = blocker_obj
            .and_then(|b| b.get("limit"))
            .map(crate::projection::value_to_py_str)
            .unwrap_or_else(|| "None".to_owned());
        notes.push(format!(
            "Limit: {res} cannot be obtained now; stays unverified: {lim}"
        ));
    } else if let Some(dd) = dead_dispatch {
        notes.push(dd);
    } else if let Some(ddep) = dead_dependency {
        notes.push(format!("{ddep}; its wait ended"));
    } else if let Some(w) = wait {
        notes.push(format!("Waiting for: {w}"));
    } else {
        for (aid, ph) in links {
            if !ph.is_empty() {
                notes.push(format!("assignment {aid} ({ph})"));
            } else {
                notes.push(format!("assignment {aid}"));
            }
        }
    }
    if known && row_is_idle(task, links, active_ref, assignment_ids, phases, revisions) {
        notes.push("idle: dispatch or cancel".to_owned());
    }
    if !notes.is_empty() {
        line.push_str(": ");
        line.push_str(&notes.join("; "));
    }
    let facts = if !known {
        "dispatch facts unreadable".to_owned()
    } else if has_live {
        "dispatched: yes; open 0 continuation turns without a dispatch".to_owned()
    } else if assigned == Some(true) {
        let mut linked_ids: Vec<String> = links.iter().map(|(aid, _)| aid.clone()).collect();
        if kind == "active_dispatch" {
            if let Some(aid) = blocker_obj
                .and_then(|b| b.get("assignmentId"))
                .and_then(Value::as_str)
            {
                linked_ids.push(aid.to_owned());
            }
        }
        match idle_turns_since_end(task, &linked_ids, wake_times, ended_at) {
            None => "dispatched: ended; continuation turns unreadable".to_owned(),
            Some(count) => format!(
                "dispatched: ended; idle {count} continuation turn{} since last Worker ended",
                if count == 1 { "" } else { "s" }
            ),
        }
    } else {
        let first = task.get("firstSeenAt").and_then(strict_i64);
        match wake_times {
            None => "dispatched: no; continuation turns unreadable".to_owned(),
            Some(wakes) => {
                let count = wakes
                    .iter()
                    .filter(|&&at| first.is_none_or(|f| at >= f))
                    .count();
                format!(
                    "dispatched: no; open {count} continuation turn{} without a dispatch",
                    if count == 1 { "" } else { "s" }
                )
            }
        }
    };
    format!("{line} ({facts}){}", task_key_suffix(task))
}

pub fn stale_in_progress_lines(
    tasks: &[Value],
    active: &Map<String, Value>,
    dispatched: Option<&HashMap<String, Vec<(String, String)>>>,
    active_ids: &HashSet<String>,
    assignment_ids: Option<&HashSet<String>>,
    phases: &HashMap<String, String>,
    wake_times: Option<&[i64]>,
    ended_at: &HashMap<String, i64>,
) -> Vec<String> {
    let Some(disp) = dispatched else {
        return Vec::new();
    };
    if tasks.is_empty() {
        return Vec::new();
    }
    let mut stale = Vec::new();
    for task in tasks {
        if task.get("status").and_then(Value::as_str) != Some("in_progress") {
            continue;
        }
        let task_key = task.get("key").and_then(Value::as_str);
        if task_key.is_some_and(|k| active.contains_key(k)) {
            continue;
        }
        let blocker_obj = task.get("blocker").and_then(Value::as_object);
        let blocker_id = blocker_obj
            .filter(|b| b.get("kind").and_then(Value::as_str) == Some("active_dispatch"))
            .and_then(|b| b.get("assignmentId"))
            .and_then(Value::as_str);
        if blocker_id.is_some_and(|id| active_ids.contains(id)) {
            continue;
        }
        let links: &[(String, String)] = task_key
            .and_then(|k| disp.get(k))
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let mut dead_blocker: Option<(&str, &str)> = None;
        if let Some(bid) = blocker_id.filter(|s| !s.is_empty()) {
            if assignment_ids.is_some_and(|aids| !aids.contains(bid)) {
                dead_blocker = Some((bid, "not in this Coordinator binding"));
            } else if let Some(ph) = phases.get(bid) {
                if DEAD_WORKER_PHASES.contains(&ph.as_str()) {
                    dead_blocker = Some((bid, ph.as_str()));
                }
            }
        }
        let dead_links: Vec<(&str, &str)> = links
            .iter()
            .filter(|(_, ph)| DEAD_WORKER_PHASES.contains(&ph.as_str()))
            .map(|(id, ph)| (id.as_str(), ph.as_str()))
            .collect();
        let (last_id, last_phase, linked_ids) = if let Some((bid, bph)) = dead_blocker {
            let mut ids = vec![bid.to_owned()];
            ids.extend(links.iter().map(|(aid, _)| aid.clone()));
            (bid, bph, ids)
        } else if !links.is_empty() && dead_links.len() == links.len() {
            let (lid, lph) = dead_links[0];
            let ids = links.iter().map(|(aid, _)| aid.clone()).collect();
            (lid, lph, ids)
        } else {
            continue;
        };
        let count = idle_turns_since_end(task, &linked_ids, wake_times, Some(ended_at));
        let detail = match count {
            None => last_phase.to_owned(),
            Some(c) => format!(
                "{last_phase}; idle {c} continuation turn{} since ending",
                if c == 1 { "" } else { "s" }
            ),
        };
        let title = task.get("title").and_then(Value::as_str).unwrap_or("");
        stale.push(format!(
            "- [stale_in_progress] {title}: last Worker {last_id} ({detail}){}",
            task_key_suffix(task)
        ));
    }
    stale
}

pub fn review_loop_line(loop_obj: &Value, known_workers: Option<&HashSet<String>>) -> String {
    let loop_id = loop_obj
        .get("loop_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let status = loop_obj.get("status").and_then(Value::as_str).unwrap_or("");
    let round = loop_obj.get("round").and_then(strict_i64).unwrap_or(0);
    let mut line = format!("- {loop_id}: {status}, round {round}");
    if let Some(workers) = loop_obj.get("workers").and_then(Value::as_array) {
        if !workers.is_empty() {
            let aids: Vec<&str> = workers
                .iter()
                .filter_map(|w| w.get("assignment_id").and_then(Value::as_str))
                .collect();
            line.push_str(&format!("; Workers: {}", aids.join(", ")));
            if let Some(known) = known_workers {
                let any_missing = aids.iter().any(|aid| !known.contains(*aid));
                if any_missing {
                    line.push_str(
                        " (not in this binding's assignment records: unproven, not a failed review)",
                    );
                }
            }
        }
    }
    if loop_obj.get("stale_binding").is_some_and(is_truthy) {
        let br = loop_obj
            .get("binding_revision")
            .map(crate::projection::value_to_py_str)
            .unwrap_or_else(|| "None".to_owned());
        line.push_str(&format!("; stale binding r{br} (a new poll refuses it)"));
    }
    let title = loop_obj
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("")
        .split('\n')
        .next()
        .unwrap_or("");
    if !title.is_empty() {
        line.push_str(&format!(" \u{2014} {title}"));
    }
    line
}

pub fn continuation_context_subject(text: &str) -> Option<String> {
    let start = text.find(HEADER)?;
    let rest = &text[start + HEADER.len()..];
    let mut subject: Vec<String> = Vec::new();
    for raw_line in rest.split('\n') {
        let skip = matches!(
            raw_line,
            BOARD_HEADING
                | QUESTIONS_HEADING
                | WORKERS_HEADING
                | REVIEW_LOOPS_HEADING
                | NO_WORKER
                | IDLE_NOTE
                | LIMIT_NOTE
                | UNKNOWN_HEADING
                | ACTIVE_HEADING
                | STALE_IN_PROGRESS_HEADING
                | DROPPED_HEADING
        ) || LEGACY_HEADINGS.contains(&raw_line)
            || raw_line.starts_with(EMPTY_BOARD)
            || raw_line.starts_with("- [active_owner] ")
            || raw_line.starts_with("- [stale_in_progress] ")
            || (raw_line.starts_with('(') && raw_line.contains(UNREADABLE));
        if skip {
            continue;
        }
        let line = re_task_key_suffix().replace(raw_line, "");
        if let Some(caps) = re_worker_item().captures(&line) {
            if let Some(t) = caps.name("title") {
                subject.push(t.as_str().to_owned());
            }
        } else if let Some(caps) = re_question_item().captures(&line) {
            if let Some(q) = caps.name("question").filter(|m| !m.as_str().is_empty()) {
                subject.push(q.as_str().to_owned());
            }
            if let Some(d) = caps.name("default").filter(|m| !m.as_str().is_empty()) {
                subject.push(d.as_str().to_owned());
            }
        } else if let Some(caps) = re_task_item().captures(&line) {
            let title = caps.name("title").map(|m| m.as_str()).unwrap_or("");
            let prog = caps.name("progress").map(|m| m.as_str()).unwrap_or("");
            let note = re_board_facts().replace(prog, "");
            let note = note.replace("idle: dispatch or cancel", "");
            let note = note.trim_matches(|c| c == ';' || c == ' ');
            if !title.is_empty() {
                subject.push(title.to_owned());
            }
            if !note.is_empty() {
                subject.push(note.to_owned());
            }
        } else if !line.trim().is_empty() {
            subject.push(line.into_owned());
        }
    }
    Some(subject.join("\n"))
}

pub fn undispatched_wake_reply(turn: &Value) -> bool {
    if turn.get("status").and_then(Value::as_str) != Some("failed") {
        return false;
    }
    let Some(attempt_id) = turn
        .get("currentAttemptId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return false;
    };
    let projection = turn.get("projection").and_then(Value::as_object);
    if turn.get("toolRounds").is_some_and(is_truthy) {
        return false;
    }
    if let Some(p) = projection {
        for key in [
            "content",
            "thinking",
            "toolRounds",
            "toolSummary",
            "apiRounds",
            "images",
            "_responsesItems",
            "_anthropicContentBlocks",
            "_userSteerInjects",
        ] {
            if p.get(key).is_some_and(is_truthy) {
                return false;
            }
        }
        if let Some(segs) = p.get("segments").and_then(Value::as_array) {
            for seg in segs {
                let Some(sobj) = seg.as_object() else {
                    return false;
                };
                if sobj.get("type").and_then(Value::as_str) == Some("system_note")
                    && sobj.get("action").and_then(Value::as_str) == Some("prompt")
                {
                    continue;
                }
                if sobj.get("type").and_then(Value::as_str) != Some("text")
                    || sobj.get("text").is_some_and(is_truthy)
                {
                    return false;
                }
            }
        }
    }
    let settlement = turn.get("settlement").and_then(Value::as_object);
    if settlement
        .and_then(|s| s.get("cause"))
        .and_then(Value::as_str)
        != Some("generation_error")
    {
        return false;
    }
    let Some(error) = settlement
        .and_then(|s| s.get("error"))
        .and_then(Value::as_object)
    else {
        return false;
    };
    let Some(attr) = error.get("failureAttribution").and_then(Value::as_object) else {
        return false;
    };
    if attr.get("roundNum").and_then(strict_i64) != Some(1) {
        return false;
    }
    if error.get("origin").and_then(Value::as_str) == Some("local")
        && error.get("providerReached") == Some(&Value::Bool(false))
        && matches!(
            error.get("failureStage").and_then(Value::as_str),
            Some("prompt_admission" | "context_compaction")
        )
    {
        return error
            .get("reason")
            .and_then(Value::as_str)
            .is_some_and(|r| SUMMARY_REFUSALS.contains(&r));
    }
    let Some(raw) = error.get("raw").and_then(Value::as_str) else {
        return false;
    };
    if error.get("source").and_then(Value::as_str) != Some("orchestrator")
        || error.get("providerReached") == Some(&Value::Bool(true))
    {
        return false;
    }
    let Some(caps) = re_legacy_summary_refusal().captures(raw) else {
        return false;
    };
    let code = &caps["code"];
    if !SUMMARY_REFUSALS.contains(&code) {
        return false;
    }
    let Some(entries) = projection
        .and_then(|p| p.get("activityTimeline"))
        .and_then(Value::as_object)
        .and_then(|t| t.get("entries"))
        .and_then(Value::as_array)
    else {
        return false;
    };
    entries.iter().any(|entry| {
        entry.as_object().is_some_and(|e| {
            e.get("attemptId").and_then(Value::as_str) == Some(attempt_id)
                && e.get("reasonCode").and_then(Value::as_str) == Some("context_compaction")
                && e.get("trigger").and_then(Value::as_str) == Some("dispatch_guard")
                && e.get("status").and_then(Value::as_str) == Some("failed")
                && e.get("roundNum").and_then(strict_i64) == Some(0)
                && e.get("detailArgs")
                    .and_then(Value::as_object)
                    .and_then(|d| d.get("code"))
                    .and_then(Value::as_str)
                    == Some(code)
        })
    })
}

/// Split context into `(brief, shared, workers)` when `content` carries `HEADER`.
pub fn split_wake_content(content: &str) -> Option<(String, String, String)> {
    let (brief, context) = content.split_once(HEADER)?;
    if context.contains(HEADER) {
        return None;
    }
    let marker = format!("\n{WORKERS_HEADING}\n");
    if let Some((shared, workers)) = context.rsplit_once(&marker) {
        Some((
            brief.to_owned(),
            shared.to_owned(),
            format!("{WORKERS_HEADING}\n{workers}"),
        ))
    } else {
        Some((brief.to_owned(), context.to_owned(), String::new()))
    }
}

/// Apply wake-elision pass over rows given per-row pre-parsed `(brief, shared, workers)` optional parts.
pub fn replay_wake_inputs_apply(
    rows: &[Value],
    plain_parts: &[Option<(String, String, String)>],
    target_turn_id: Option<&str>,
) -> Value {
    let mut seen_shared: HashSet<String> = HashSet::new();
    let mut seen_workers: HashSet<(String, String)> = HashSet::new();
    let mut reply: Option<&Value> = None;
    let mut edits: Vec<(usize, Option<String>)> = Vec::new();
    for idx in (0..rows.len()).rev() {
        let turn = &rows[idx];
        let kind = turn.get("kind").and_then(Value::as_str).unwrap_or("");
        if kind.starts_with("coordinator_report.") {
            continue;
        }
        if kind == "reply" && turn.get("actor").and_then(Value::as_str) == Some("assistant") {
            if reply.is_some() {
                seen_shared.clear();
                seen_workers.clear();
            }
            reply = Some(turn);
            continue;
        }
        let parts = plain_parts.get(idx).and_then(|p| p.as_ref());
        let following = reply.take();
        let (Some((brief, shared, workers)), Some(following)) = (parts, following) else {
            seen_shared.clear();
            seen_workers.clear();
            continue;
        };
        if following.get("parentTurnId") != turn.get("turnId")
            || following.get("laneId") != turn.get("laneId")
        {
            seen_shared.clear();
            seen_workers.clear();
            continue;
        }
        let f_tid = following.get("turnId").and_then(Value::as_str);
        if f_tid == target_turn_id || !undispatched_wake_reply(following) {
            seen_shared.clear();
            seen_workers.clear();
        }
        let drop_shared = seen_shared.contains(shared);
        let drop_workers = seen_workers.contains(&(brief.clone(), workers.clone()));
        if (!shared.is_empty() && drop_shared) || (!workers.is_empty() && drop_workers) {
            if drop_shared && drop_workers {
                edits.push((idx, None));
            } else {
                let mut evidence_parts = Vec::new();
                if !shared.is_empty() && !drop_shared {
                    evidence_parts.push(shared.as_str());
                }
                if !workers.is_empty() && !drop_workers {
                    evidence_parts.push(workers.as_str());
                }
                let evidence = evidence_parts.join("\n");
                let mut content =
                    format!("{brief}\n\n[Repeated continuation evidence appears in a later wake.]");
                if !evidence.is_empty() {
                    content.push_str(HEADER);
                    content.push_str(&evidence);
                }
                edits.push((idx, Some(content)));
            }
        }
        seen_shared.insert(shared.clone());
        seen_workers.insert((brief.clone(), workers.clone()));
    }
    json!({"edits": edits})
}

// ── coordinator_work_evidence & coordinator_progress_evidence ────────

pub fn unknown_work_evidence() -> Value {
    json!({
        "scope": "latest_request",
        "coverage": "unknown",
        "requestId": null,
        "sourceTurnId": null,
        "rows": [],
    })
}

pub fn work_evidence_phase(view: &Value) -> &'static str {
    let Some(exec) = view.get("execution").and_then(Value::as_object) else {
        return "unknown";
    };
    let review = view.get("review").and_then(Value::as_object);
    if let Some(rev) = review {
        if rev.get("resultRevision") != exec.get("resultRevision") {
            return "unknown";
        }
    }
    if view.get("revoked").is_some_and(is_truthy) {
        return "ended";
    }
    let status = exec.get("status").and_then(Value::as_str).unwrap_or("");
    match status {
        "queued" | "pending" => return "queued",
        "running" => return "active",
        "held" => return "held",
        "failed" | "cancelled" | "interrupted" | "truncated" | "superseded" => return "ended",
        "completed" => {}
        _ => return "unknown",
    }
    let Some(rev) = review else {
        return "awaiting_review";
    };
    if rev.get("decision").and_then(Value::as_str) != Some("accept") {
        return "ended";
    }
    let receipt = view.get("delivery").and_then(Value::as_object);
    let publication = view.get("publication").and_then(Value::as_object);
    let pub_sha = publication
        .and_then(|p| p.get("checkpointSha"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let rec_sha = receipt
        .and_then(|r| r.get("checkpointSha"))
        .and_then(Value::as_str);
    if publication.and_then(|p| p.get("resultRevision")) != exec.get("resultRevision")
        || publication.and_then(|p| p.get("grantRevision")) != view.get("grantRevision")
        || pub_sha.is_none()
        || pub_sha != rec_sha
    {
        return "unknown";
    }
    if view.get("canonicalDelivery").is_some_and(is_truthy) {
        return "delivered";
    }
    match receipt
        .and_then(|r| r.get("status"))
        .and_then(Value::as_str)
    {
        Some("blocked" | "failed" | "preserved") => "held",
        Some("working" | "pending" | "queued") => "awaiting_delivery",
        Some("closed") => "ended",
        _ => "unknown",
    }
}

pub fn phase_for_unlinked(task: &Value) -> &'static str {
    phase_for_unlinked_with_questions(task, None)
}

pub fn phase_for_unlinked_with_questions(
    task: &Value,
    active_question_ids: Option<&HashSet<String>>,
) -> &'static str {
    let status = task.get("status").and_then(Value::as_str).unwrap_or("");
    if !OPEN_STATUSES.contains(&status) {
        return match status {
            "completed" => "completed",
            "cancelled" => "cancelled",
            _ => "unknown",
        };
    }
    let blocker = task.get("blocker").and_then(Value::as_object);
    let kind = blocker
        .and_then(|b| b.get("kind"))
        .and_then(Value::as_str)
        .unwrap_or("");
    match kind {
        "needs_external_resource" => {
            if blocker.and_then(|b| b.get("unavailable")) == Some(&Value::Bool(true)) {
                "limit"
            } else {
                "waiting"
            }
        }
        "needs_owner_decision" => {
            if let Some(active_qs) = active_question_ids {
                if crate::progress::task_is_dangling_decision(task, active_qs) {
                    return "dangling_decision";
                }
            }
            "waiting"
        }
        "blocked_by_dependency" => "waiting",
        "next_action" => {
            if status == "pending" {
                let empty_set = HashSet::new();
                let empty_map = HashMap::new();
                if crate::progress::task_is_idle(task, &empty_set, &empty_map) {
                    "idle"
                } else {
                    "ready_to_dispatch"
                }
            } else {
                "ready_to_dispatch"
            }
        }
        _ => {
            if status == "in_progress" {
                "unverified"
            } else {
                "idle"
            }
        }
    }
}

pub fn owned_assignment(
    row: &Value,
    owner: i64,
    project: &str,
    scope: &Value,
    tenant_id: &Value,
) -> bool {
    let req = row.get("request").and_then(Value::as_object);
    let grant = row.get("grant").and_then(Value::as_object);
    let (Some(r), Some(g)) = (req, grant) else {
        return false;
    };
    r.get("projectPath").and_then(Value::as_str) == Some(project)
        && r.get("coordinatorId") == scope.get("coordinatorId")
        && g.get("owner").and_then(strict_i64) == Some(owner)
        && g.contains_key("tenant")
        && g.get("tenant") == Some(tenant_id)
        && g.get("bindingRevision") == scope.get("bindingRevision")
}

pub fn progress_orphaned(rows: &[Value]) -> Vec<String> {
    let mut orphaned = Vec::new();
    for ev in rows {
        let status = ev.get("status").and_then(Value::as_str).unwrap_or("");
        if !OPEN_STATUSES.contains(&status) {
            continue;
        }
        if ev.get("phase").and_then(Value::as_str) == Some("orphaned") {
            if let Some(key) = ev.get("taskKey").and_then(Value::as_str) {
                orphaned.push(key.to_owned());
            }
        }
    }
    orphaned
}

/// Partition `progressEvidence` rows into `(dangling_decision, recheckable_wait, terminal_limit)`
/// task-key vectors so read projections expose crystal-clear wait buckets.
pub fn progress_wait_key_buckets(rows: &[Value]) -> (Vec<String>, Vec<String>, Vec<String>) {
    let mut dangling = Vec::new();
    let mut recheckable = Vec::new();
    let mut limits = Vec::new();
    for ev in rows {
        if ev.get("status").and_then(Value::as_str) != Some("pending") {
            continue;
        }
        let Some(key) = ev
            .get("taskKey")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let wait_kind = ev.get("waitKind").and_then(Value::as_str).unwrap_or("");
        let phase = ev.get("phase").and_then(Value::as_str).unwrap_or("");
        if wait_kind == "dangling_decision" || phase == "dangling_decision" {
            dangling.push(key.to_owned());
        } else if wait_kind == "external_resource" {
            recheckable.push(key.to_owned());
        } else if wait_kind == "terminal_limit" || phase == "limit" {
            limits.push(key.to_owned());
        }
    }
    (dangling, recheckable, limits)
}

/// Concise proactive hygiene notice emitted whenever a Coordinator wakes with
/// orphaned `active_dispatch` rows or any finished (`completed`/`cancelled`) rows
/// still cluttering the active board. Zero tuning hyperparameters: triggers on
/// `orphaned_count > 0 || completed + cancelled > 0`.
pub fn board_hygiene_notice(board: &Value, orphaned_count: usize) -> Option<String> {
    let tasks = board.get("tasks").and_then(Value::as_array)?;
    if tasks.is_empty() {
        return None;
    }
    let mut completed = 0usize;
    let mut cancelled = 0usize;
    for task in tasks {
        match task.get("status").and_then(Value::as_str) {
            Some("completed") => completed += 1,
            Some("cancelled") => cancelled += 1,
            _ => {}
        }
    }
    let terminal = completed + cancelled;
    if orphaned_count == 0 && terminal == 0 {
        return None;
    }
    let mut findings = Vec::new();
    if orphaned_count > 0 {
        findings.push(format!(
            "{orphaned_count} orphaned active_dispatch row(s) with no live Worker"
        ));
    }
    if terminal > 0 {
        findings.push(format!(
            "{terminal} finished row(s) ({completed} completed, {cancelled} cancelled) out of {} total",
            tasks.len()
        ));
    }
    let mut flags = Vec::new();
    if terminal > 0 {
        flags.push("\"prune_terminal\": true");
    }
    if orphaned_count > 0 {
        flags.push("\"prune_orphaned_dispatches\": true");
    }
    Some(format!(
        "[Board hygiene: {}; clean in one call with update_task_progress({{{}}}) or patch-mode remove_titles — 100% of durable task history is preserved.]",
        findings.join("; "),
        flags.join(", ")
    ))
}

pub fn progress_stalled_and_unverified(rows: &[Value]) -> (Vec<String>, Vec<String>) {
    let mut stalled = Vec::new();
    let mut unverified = Vec::new();
    for ev in rows {
        if ev.get("status").and_then(Value::as_str) != Some("in_progress") {
            continue;
        }
        let phase = ev.get("phase").and_then(Value::as_str).unwrap_or("");
        let key = ev.get("taskKey").and_then(Value::as_str).unwrap_or("");
        if STALLED_IN_PROGRESS_PHASES.contains(&phase) {
            stalled.push(key.to_owned());
        }
        if phase == "unverified" {
            unverified.push(key.to_owned());
        }
    }
    (stalled, unverified)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_identity_outcome_ownership_and_blocker_wait_cover_all_variants() {
        assert_eq!(phase_line("running"), Some("running"));
        assert_eq!(phase_line("held"), Some("delivery held"));
        assert_eq!(phase_line("unknown_phase"), None);

        // source_identity rejects ownerDelegation, multiple sub-ids, empty fields.
        assert_eq!(
            source_identity(
                &json!({"ownerDelegation": true, "conversationId": "c", "turnId": "t"})
            ),
            None
        );
        assert_eq!(
            source_identity(&json!({"conversationId": "c1", "turnId": "t1"})),
            Some(json!(["c1", "t1", null, null]))
        );
        assert_eq!(
            source_identity(&json!({"conversationId": "c1", "turnId": "t1", "excerpt": "part"})),
            Some(json!(["c1", "t1", "excerpt", "part"]))
        );
        assert_eq!(
            source_identity(
                &json!({"conversationId": "c1", "turnId": "t1", "steerId": "s1", "excerpt": "p"})
            ),
            Some(json!(["c1", "t1", "steerId", "s1:p"]))
        );
        assert_eq!(
            source_identity(
                &json!({"conversationId": "c1", "turnId": "t1", "steerId": "s1", "guidanceId": "g1"})
            ),
            None
        );

        // outcome_ownership partitions active vs unknown vs dropped cleanly.
        let mut active = Map::new();
        active.insert("k1".to_owned(), json!(["a1"]));
        active.insert("k_drop_live".to_owned(), json!(["a2"]));
        let routed = HashSet::from(["k_routed".to_owned()]);
        let owned = outcome_ownership(
            &[
                json!({"key": "k1"}),
                json!({"key": "k_routed"}),
                json!({"key": "k_unknown"}),
            ],
            &active,
            &[
                json!({"key": "k_drop_live"}),
                json!({"key": "k_drop_hist", "historicalOnly": true}),
                json!({"key": "k_drop_unowned"}),
            ],
            &routed,
        );
        assert_eq!(
            owned["active"],
            json!({"k1": ["a1"], "k_drop_live": ["a2"]})
        );
        assert_eq!(owned["unknown"], json!([{"key": "k_unknown"}]));
        assert_eq!(owned["dropped"].as_array().unwrap().len(), 2);

        // blocker_wait formats every blocker kind and returns None for unavailable limit.
        assert_eq!(
            blocker_wait(&json!({"kind": "active_dispatch", "assignmentId": "a1"})).as_deref(),
            Some("Worker a1 is running")
        );
        assert_eq!(
            blocker_wait(
                &json!({"kind": "blocked_by_dependency", "assignmentId": "a1", "revision": 2})
            )
            .as_deref(),
            Some("assignment a1 at revision 2")
        );
        assert_eq!(
            blocker_wait(&json!({"kind": "needs_external_resource", "resource": "API", "check": "curl", "ownerAction": "set key"})).as_deref(),
            Some("API (proved by: curl); you: set key")
        );
        assert_eq!(
            blocker_wait(
                &json!({"kind": "needs_external_resource", "resource": "GPU", "check": "smi", "unavailable": true})
            ),
            None
        );
        assert_eq!(
            blocker_wait(
                &json!({"kind": "needs_owner_decision", "questionId": "q1", "question": "Ship?"})
            )
            .as_deref(),
            Some("your answer to q1: Ship?")
        );
        assert_eq!(
            blocker_wait(&json!({"kind": "next_action", "action": "run tests"})).as_deref(),
            Some("next action: run tests")
        );
    }

    #[test]
    fn board_task_line_stale_in_progress_review_loop_line_and_subject_work() {
        let mut dispatched: HashMap<String, Vec<(String, String)>> = HashMap::new();
        dispatched.insert(
            "k_dead".to_owned(),
            vec![("a_dead".to_owned(), "ended".to_owned())],
        );
        let active_ids = HashSet::from(["a_live".to_owned()]);
        let assignment_ids =
            HashSet::from(["a_live".to_owned(), "a_dead".to_owned(), "a_dep".to_owned()]);
        let phases = HashMap::from([
            ("a_dead".to_owned(), "ended".to_owned()),
            ("a_dep".to_owned(), "needs_review".to_owned()),
        ]);
        let revisions = HashMap::from([("a_dep".to_owned(), json!(2))]);
        let ended_at = HashMap::from([("a_dead".to_owned(), 100)]);
        let wakes = [50, 150, 250];

        // 1. Live active_dispatch line
        let live_line = board_task_line(
            &json!({"title": "Build", "status": "in_progress", "due": "2026-12-01", "blocker": {"kind": "active_dispatch", "assignmentId": "a_live"}}),
            Some(&dispatched),
            Some(&assignment_ids),
            Some(&active_ids),
            Some(&wakes),
            Some(&phases),
            Some(&revisions),
            Some(&ended_at),
        );
        assert!(live_line.contains("- [in_progress] Build (due 2026-12-01)"));
        assert!(live_line.contains("Waiting for: Worker a_live is running"));
        assert!(live_line.contains("dispatched: yes; open 0 continuation turns"));

        // 2. Dead dependency with revision mismatch -> marked idle
        let dead_dep = board_task_line(
            &json!({"title": "WaitDep", "status": "pending", "blocker": {"kind": "blocked_by_dependency", "assignmentId": "a_dep", "revision": 1}}),
            Some(&dispatched),
            Some(&assignment_ids),
            Some(&active_ids),
            Some(&wakes),
            Some(&phases),
            Some(&revisions),
            Some(&ended_at),
        );
        assert!(dead_dep.contains("not the pinned revision 1; its wait ended"));
        assert!(dead_dep.contains("idle: dispatch or cancel"));

        // 3. Limit row formats Limit note without marking idle.
        let limit_line = board_task_line(
            &json!({"title": "Bench", "status": "pending", "blocker": {"kind": "needs_external_resource", "resource": "H100", "unavailable": true, "limit": "unbenchmarked"}}),
            Some(&dispatched),
            Some(&assignment_ids),
            Some(&active_ids),
            Some(&wakes),
            Some(&phases),
            Some(&revisions),
            Some(&ended_at),
        );
        assert!(limit_line.contains("- [pending, limit] Bench: Limit: H100 cannot be obtained now; stays unverified: unbenchmarked"));
        assert!(!limit_line.contains("idle: dispatch or cancel"));

        // 4. Stale in_progress line counts idle wakes since worker ended.
        let stale = stale_in_progress_lines(
            &[json!({"key": "k_dead", "title": "Stuck", "status": "in_progress"})],
            &Map::new(),
            Some(&dispatched),
            &active_ids,
            Some(&assignment_ids),
            &phases,
            Some(&wakes),
            &ended_at,
        );
        assert_eq!(stale.len(), 1);
        assert!(stale[0].contains("- [stale_in_progress] Stuck: last Worker a_dead (ended; idle 2 continuation turns since ending)"));

        // 5. review_loop_line flags missing workers and stale binding.
        let rl = review_loop_line(
            &json!({
                "loop_id": "review-loop-1",
                "status": "reviewing",
                "round": 2,
                "workers": [{"assignment_id": "w_unknown"}],
                "stale_binding": true,
                "binding_revision": 4,
                "title": "Audit\nignored line 2"
            }),
            Some(&assignment_ids),
        );
        assert!(rl.contains("review-loop-1: reviewing, round 2"));
        assert!(rl.contains("not in this binding's assignment records"));
        assert!(rl.contains("stale binding r4"));
        assert!(rl.ends_with("— Audit"));

        // 6. continuation_context_subject extracts tasks, questions (with default), and workers.
        let text = format!(
            "Brief{HEADER}{BOARD_HEADING}\n\
             - [in_progress] Build crate: Waiting for: Worker a1 is running (dispatched: yes; open 0 continuation turns without a dispatch) (task key 0123456789abcdef0123456789abcdef)\n\
             {QUESTIONS_HEADING}\n\
             - Deploy now? (your default meanwhile: hold) [Turn t9]\n\
             {WORKERS_HEADING}\n\
             - a1: running — Compile module"
        );
        let subj = continuation_context_subject(&text).unwrap();
        assert!(subj.contains("Build crate"));
        assert!(subj.contains("Deploy now?"));
        assert!(subj.contains("hold"));
        assert!(subj.contains("Compile module"));
    }

    #[test]
    fn undispatched_wake_reply_split_wake_and_replay_elision_work() {
        let local_fail_reply = json!({
            "turnId": "r1",
            "parentTurnId": "u1",
            "laneId": "main",
            "kind": "reply",
            "actor": "assistant",
            "status": "failed",
            "currentAttemptId": "att-1",
            "projection": {"segments": [{"type": "system_note", "action": "prompt"}]},
            "settlement": {
                "cause": "generation_error",
                "error": {
                    "origin": "local",
                    "providerReached": false,
                    "failureStage": "context_compaction",
                    "reason": "summary_dispatch_failed",
                    "failureAttribution": {"roundNum": 1}
                }
            }
        });
        assert!(undispatched_wake_reply(&local_fail_reply));

        // Reply that already produced content is NOT undispatched.
        let mut with_content = local_fail_reply.clone();
        with_content["projection"]["content"] = json!("partial");
        assert!(!undispatched_wake_reply(&with_content));

        // split_wake_content splits brief/shared/workers and rejects double HEADER.
        let wake_text = format!("Brief{HEADER}Board info\n{WORKERS_HEADING}\n- w1: running");
        let (brief, shared, workers) = split_wake_content(&wake_text).unwrap();
        assert_eq!(brief, "Brief");
        assert_eq!(shared, "Board info");
        assert!(workers.starts_with(WORKERS_HEADING));
        assert!(split_wake_content(&format!("A{HEADER}B{HEADER}C")).is_none());

        // replay_wake_inputs_apply elides identical earlier wake preceding an undispatched failure.
        let mut reply2 = local_fail_reply.clone();
        reply2["turnId"] = json!("r2");
        reply2["parentTurnId"] = json!("u2");
        let rows = vec![
            json!({"turnId": "u1", "laneId": "main", "kind": "wake", "actor": "system"}),
            local_fail_reply,
            json!({"turnId": "u2", "laneId": "main", "kind": "wake", "actor": "system"}),
            reply2,
        ];
        let parts = vec![
            Some((
                "Brief".to_owned(),
                "Shared".to_owned(),
                "Workers".to_owned(),
            )),
            None,
            Some((
                "Brief".to_owned(),
                "Shared".to_owned(),
                "Workers".to_owned(),
            )),
            None,
        ];
        let applied = replay_wake_inputs_apply(&rows, &parts, None);
        // u1 has identical shared & workers to later u2 -> completely elided (None).
        assert_eq!(applied["edits"], json!([[0, null]]));

        // Partial overlap (same shared, different workers) keeps non-repeated workers with elision note.
        let parts_partial = vec![
            Some((
                "Brief".to_owned(),
                "Shared".to_owned(),
                "Workers-Old".to_owned(),
            )),
            None,
            Some((
                "Brief".to_owned(),
                "Shared".to_owned(),
                "Workers-New".to_owned(),
            )),
            None,
        ];
        let partial = replay_wake_inputs_apply(&rows, &parts_partial, None);
        let edited_text = partial["edits"][0][1].as_str().unwrap();
        assert!(edited_text.contains("Repeated continuation evidence"));
        assert!(edited_text.contains("Workers-Old"));
        assert!(!edited_text.contains("Shared"));
    }

    #[test]
    fn work_evidence_phase_unlinked_ownership_and_stalled_projection_match_contract() {
        assert_eq!(unknown_work_evidence()["coverage"], "unknown");
        assert_eq!(
            work_evidence_phase(&json!({"execution": null, "review": null})),
            "unknown"
        );
        assert_eq!(
            work_evidence_phase(&json!({"execution": {"status": "queued", "resultRevision": 1}})),
            "queued"
        );
        assert_eq!(
            work_evidence_phase(&json!({"execution": {"status": "running", "resultRevision": 1}})),
            "active"
        );
        assert_eq!(
            work_evidence_phase(&json!({"execution": {"status": "held", "resultRevision": 1}})),
            "held"
        );
        assert_eq!(
            work_evidence_phase(
                &json!({"revoked": true, "execution": {"status": "running", "resultRevision": 1}})
            ),
            "ended"
        );
        assert_eq!(
            work_evidence_phase(
                &json!({"execution": {"status": "completed", "resultRevision": 1}, "review": {"resultRevision": 2}})
            ),
            "unknown"
        );
        assert_eq!(
            work_evidence_phase(
                &json!({"execution": {"status": "completed", "resultRevision": 1}, "review": {"resultRevision": 1, "decision": "reject"}})
            ),
            "ended"
        );
        assert_eq!(
            work_evidence_phase(&json!({
                "grantRevision": 1,
                "canonicalDelivery": true,
                "execution": {"status": "completed", "resultRevision": 1},
                "review": {"resultRevision": 1, "decision": "accept"},
                "publication": {"resultRevision": 1, "grantRevision": 1, "checkpointSha": "abc"},
                "delivery": {"checkpointSha": "abc", "status": "delivered"}
            })),
            "delivered"
        );
        assert_eq!(
            work_evidence_phase(&json!({
                "grantRevision": 1,
                "canonicalDelivery": false,
                "execution": {"status": "completed", "resultRevision": 1},
                "review": {"resultRevision": 1, "decision": "accept"},
                "publication": {"resultRevision": 1, "grantRevision": 1, "checkpointSha": "abc"},
                "delivery": {"checkpointSha": "abc", "status": "queued"}
            })),
            "awaiting_delivery"
        );

        assert_eq!(
            phase_for_unlinked(&json!({"status": "completed"})),
            "completed"
        );
        assert_eq!(
            phase_for_unlinked(&json!({"status": "cancelled"})),
            "cancelled"
        );
        assert_eq!(
            phase_for_unlinked(
                &json!({"status": "pending", "blocker": {"kind": "needs_external_resource", "unavailable": true}})
            ),
            "limit"
        );
        assert_eq!(
            phase_for_unlinked(
                &json!({"status": "pending", "blocker": {"kind": "needs_owner_decision"}})
            ),
            "waiting"
        );
        let live_qs = HashSet::from(["hg_real".to_owned()]);
        assert_eq!(
            phase_for_unlinked_with_questions(
                &json!({"status": "pending", "blocker": {"kind": "needs_owner_decision", "questionId": "hg_real", "question": "Proceed?"}}),
                Some(&live_qs)
            ),
            "waiting"
        );
        assert_eq!(
            phase_for_unlinked_with_questions(
                &json!({"status": "pending", "blocker": {"kind": "needs_owner_decision", "questionId": "paper3_wording", "question": "Proceed?"}}),
                Some(&live_qs)
            ),
            "dangling_decision"
        );
        assert_eq!(
            phase_for_unlinked(
                &json!({"status": "pending", "blocker": {"kind": "next_action", "action": "run tests"}})
            ),
            "ready_to_dispatch"
        );
        assert_eq!(
            phase_for_unlinked(
                &json!({"status": "pending", "blocker": {"kind": "next_action", "action": "wait"}})
            ),
            "idle"
        );
        assert_eq!(
            phase_for_unlinked(&json!({"status": "in_progress"})),
            "unverified"
        );

        let scope = json!({"coordinatorId": "c1", "bindingRevision": 3});
        let row = json!({
            "request": {"projectPath": "/p", "coordinatorId": "c1"},
            "grant": {"owner": 7, "tenant": "t1", "bindingRevision": 3}
        });
        assert!(owned_assignment(&row, 7, "/p", &scope, &json!("t1")));
        assert!(!owned_assignment(&row, 8, "/p", &scope, &json!("t1")));
        assert!(!owned_assignment(&row, 7, "/other", &scope, &json!("t1")));

        let rows = [
            json!({"status": "in_progress", "phase": "ended", "taskKey": "k1"}),
            json!({"status": "in_progress", "phase": "unverified", "taskKey": "k2"}),
            json!({"status": "pending", "phase": "ended", "taskKey": "k3"}),
            json!({"status": "in_progress", "phase": "orphaned", "taskKey": "k4"}),
            json!({"status": "pending", "phase": "orphaned", "waitKind": "orphaned_dispatch", "taskKey": "k5"}),
            json!({"status": "pending", "phase": "dangling_decision", "waitKind": "dangling_decision", "taskKey": "k6"}),
            json!({"status": "pending", "phase": "waiting", "waitKind": "external_resource", "taskKey": "k7"}),
            json!({"status": "pending", "phase": "limit", "waitKind": "terminal_limit", "taskKey": "k8"}),
        ];
        let (stalled, unverified) = progress_stalled_and_unverified(&rows);
        assert_eq!(stalled, vec!["k1".to_owned(), "k4".to_owned()]);
        assert_eq!(unverified, vec!["k2".to_owned()]);
        assert_eq!(
            progress_orphaned(&rows),
            vec!["k4".to_owned(), "k5".to_owned()]
        );
        assert_eq!(
            progress_wait_key_buckets(&rows),
            (
                vec!["k6".to_owned()],
                vec!["k7".to_owned()],
                vec!["k8".to_owned()]
            )
        );

        // board_hygiene_notice: None on clean open-only board, concise summary when terminal or orphaned rows exist.
        let clean_board = json!({"tasks": [{"title": "Live", "status": "in_progress"}]});
        assert_eq!(board_hygiene_notice(&clean_board, 0), None);
        let dirty_board = json!({"tasks": [
            {"title": "Done", "status": "completed"},
            {"title": "Drop", "status": "cancelled"},
            {"title": "Stuck", "status": "in_progress"}
        ]});
        let notice = board_hygiene_notice(&dirty_board, 1).unwrap();
        assert!(notice.contains("1 orphaned active_dispatch"));
        assert!(notice.contains("2 finished row(s) (1 completed, 1 cancelled)"));
        assert!(notice.contains("\"prune_terminal\": true"));
        assert!(notice.contains("\"prune_orphaned_dispatches\": true"));
        assert!(notice.contains("remove_titles"));
    }
}
