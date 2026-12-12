//! Coordinator task history identity, folding, transcript replay, pagination
//! (`packages/tofu-front-rs/host/src/routes/conversations.rs`), and report links
//! (`packages/tofu-front-rs/host/src/routes/conversations.rs`).

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::commitments::due_ms;
use crate::error::RpcError;
use crate::progress::{board_from_plan, board_from_update};
use crate::text::{collapse_ws, is_truthy, py_json_dumps, sha256_hex, strict_i64};

const OPEN_STATUSES: &[&str] = &["pending", "in_progress"];

fn digest_parts(parts: &[Value]) -> String {
    let raw = py_json_dumps(&Value::Array(parts.to_vec()), false, false, false);
    sha256_hex(raw.as_bytes())
}

pub fn title_key(title: &str) -> String {
    digest_parts(&[
        Value::String("title".to_owned()),
        Value::String(title.to_owned()),
    ])[..32]
        .to_owned()
}

pub fn unique_key(title: &str, revision: i64, index: usize) -> String {
    digest_parts(&[
        Value::String("task".to_owned()),
        Value::String(title.to_owned()),
        Value::from(revision),
        Value::from(index as i64),
    ])[..32]
        .to_owned()
}

/// Per-page limit of the existing record.list authority.
pub const HISTORY_RECORD_PAGE_SIZE: usize = 1000;

pub fn progress_head_key(owner: u64, project_path: &str) -> String {
    let path = py_json_dumps(&json!(project_path), false, false, false);
    format!("{owner}:{}", sha256_hex(path.as_bytes()))
}

pub fn scope_prefix(scope: &Value) -> String {
    let owner = scope
        .get("owner")
        .map(crate::projection::value_to_py_str)
        .unwrap_or_default();
    let d = digest_parts(&[
        scope.get("projectPath").cloned().unwrap_or(Value::Null),
        scope.get("coordinatorId").cloned().unwrap_or(Value::Null),
        scope.get("bindingRevision").cloned().unwrap_or(Value::Null),
    ]);
    format!("{owner}:{d}:")
}

/// Exact Rust port of Python's `difflib.SequenceMatcher(a, b, autojunk=False).get_opcodes()`.
pub fn sequence_matcher_opcodes<'a>(
    a: &[&'a str],
    b: &[&'a str],
) -> Vec<(&'static str, usize, usize, usize, usize)> {
    let mut b2j: HashMap<&'a str, Vec<usize>> = HashMap::new();
    for (i, &elt) in b.iter().enumerate() {
        b2j.entry(elt).or_default().push(i);
    }

    let find_longest_match =
        |alo: usize, ahi: usize, blo: usize, bhi: usize| -> (usize, usize, usize) {
            let mut besti = alo;
            let mut bestj = blo;
            let mut bestsize = 0usize;
            let mut j2len: HashMap<usize, usize> = HashMap::new();
            for (i, &elt) in a.iter().enumerate().take(ahi).skip(alo) {
                let mut newj2len: HashMap<usize, usize> = HashMap::new();
                if let Some(positions) = b2j.get(elt) {
                    for &j in positions {
                        if j < blo {
                            continue;
                        }
                        if j >= bhi {
                            break;
                        }
                        let k = if j > 0 {
                            j2len.get(&(j - 1)).copied().unwrap_or(0) + 1
                        } else {
                            1
                        };
                        newj2len.insert(j, k);
                        if k > bestsize {
                            besti = i + 1 - k;
                            bestj = j + 1 - k;
                            bestsize = k;
                        }
                    }
                }
                j2len = newj2len;
            }
            while besti > alo && bestj > blo && a[besti - 1] == b[bestj - 1] {
                besti -= 1;
                bestj -= 1;
                bestsize += 1;
            }
            while besti + bestsize < ahi
                && bestj + bestsize < bhi
                && a[besti + bestsize] == b[bestj + bestsize]
            {
                bestsize += 1;
            }
            (besti, bestj, bestsize)
        };

    let mut queue = vec![(0usize, a.len(), 0usize, b.len())];
    let mut matching_blocks = Vec::new();
    while let Some((alo, ahi, blo, bhi)) = queue.pop() {
        let (i, j, k) = find_longest_match(alo, ahi, blo, bhi);
        if k > 0 {
            matching_blocks.push((i, j, k));
            if alo < i && blo < j {
                queue.push((alo, i, blo, j));
            }
            if i + k < ahi && j + k < bhi {
                queue.push((i + k, ahi, j + k, bhi));
            }
        }
    }
    matching_blocks.sort_unstable();

    let mut non_adjacent = Vec::new();
    let (mut i1, mut j1, mut k1) = (0usize, 0usize, 0usize);
    for (i2, j2, k2) in matching_blocks {
        if i1 + k1 == i2 && j1 + k1 == j2 {
            k1 += k2;
        } else {
            if k1 > 0 {
                non_adjacent.push((i1, j1, k1));
            }
            i1 = i2;
            j1 = j2;
            k1 = k2;
        }
    }
    if k1 > 0 {
        non_adjacent.push((i1, j1, k1));
    }
    non_adjacent.push((a.len(), b.len(), 0));

    let mut opcodes = Vec::new();
    let (mut i, mut j) = (0usize, 0usize);
    for (ai, bj, size) in non_adjacent {
        let tag = if i < ai && j < bj {
            Some("replace")
        } else if i < ai {
            Some("delete")
        } else if j < bj {
            Some("insert")
        } else {
            None
        };
        if let Some(t) = tag {
            opcodes.push((t, i, ai, j, bj));
        }
        i = ai + size;
        j = bj + size;
        if size > 0 {
            opcodes.push(("equal", ai, i, bj, j));
        }
    }
    opcodes
}

pub fn returning_key(
    title: &str,
    unavailable: &HashSet<String>,
    before_revision: i64,
    history: &Map<String, Value>,
) -> Option<String> {
    let matches: Vec<&String> = history
        .iter()
        .filter(|(_, record)| {
            record.get("title").and_then(Value::as_str) == Some(title)
                && record
                    .get("firstSeenRevision")
                    .and_then(strict_i64)
                    .is_some_and(|r| r <= before_revision)
        })
        .map(|(k, _)| k)
        .collect();
    if matches.len() != 1 || unavailable.contains(matches[0]) {
        return None;
    }
    let key = matches[0];
    let record = history.get(key)?;
    if record.get("departedRevision").is_some()
        && record
            .get("changedRevision")
            .and_then(strict_i64)
            .is_some_and(|r| r <= before_revision)
    {
        return Some(key.clone());
    }
    None
}

/// Phase 1 of `plan_transition`: exact title match + SequenceMatcher single-edit rename match.
/// Returns `Vec<Option<String>>` of matched keys in board order.
pub fn plan_transition_match_existing(
    previous: &Value,
    previous_keys: &[String],
    board: &Value,
) -> Vec<Option<String>> {
    let old: Vec<&Value> = previous
        .get("tasks")
        .and_then(Value::as_array)
        .map(|a| a.iter().collect())
        .unwrap_or_default();
    let new: Vec<&Value> = board
        .get("tasks")
        .and_then(Value::as_array)
        .map(|a| a.iter().collect())
        .unwrap_or_default();
    let mut keys: Vec<Option<String>> = vec![None; new.len()];
    let mut slots: HashMap<&str, VecDeque<usize>> = HashMap::new();
    for (idx, task) in old.iter().enumerate() {
        let t = task.get("title").and_then(Value::as_str).unwrap_or("");
        slots.entry(t).or_default().push_back(idx);
    }
    for (idx, task) in new.iter().enumerate() {
        let t = task.get("title").and_then(Value::as_str).unwrap_or("");
        if let Some(q) = slots.get_mut(t) {
            if let Some(old_idx) = q.pop_front() {
                if let Some(k) = previous_keys.get(old_idx) {
                    keys[idx] = Some(k.clone());
                }
            }
        }
    }
    let old_titles: HashSet<&str> = old
        .iter()
        .map(|t| t.get("title").and_then(Value::as_str).unwrap_or(""))
        .collect();
    let new_titles: HashSet<&str> = new
        .iter()
        .map(|t| t.get("title").and_then(Value::as_str).unwrap_or(""))
        .collect();
    let has_removed = old_titles.iter().any(|t| !new_titles.contains(t));
    let has_added = new_titles.iter().any(|t| !old_titles.contains(t));
    if has_removed && has_added {
        let a: Vec<&str> = old
            .iter()
            .map(|t| t.get("title").and_then(Value::as_str).unwrap_or(""))
            .collect();
        let b: Vec<&str> = new
            .iter()
            .map(|t| t.get("title").and_then(Value::as_str).unwrap_or(""))
            .collect();
        for (tag, i1, i2, j1, j2) in sequence_matcher_opcodes(&a, &b) {
            if tag != "replace" {
                continue;
            }
            let removed: Vec<usize> = (i1..i2)
                .filter(|&idx| !new_titles.contains(a[idx]))
                .collect();
            let added: Vec<usize> = (j1..j2)
                .filter(|&idx| !old_titles.contains(b[idx]))
                .collect();
            if removed.len() != 1 || added.len() != 1 {
                continue;
            }
            let before_status = old[removed[0]]
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("");
            let after_status = new[added[0]]
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("");
            if OPEN_STATUSES.contains(&before_status) || before_status == after_status {
                if let Some(k) = previous_keys.get(removed[0]) {
                    keys[added[0]] = Some(k.clone());
                }
            }
        }
    }
    keys
}

/// Complete `plan_transition` given an in-memory history map (used by `fold_boards` and pure callers).
pub fn plan_transition_in_memory(
    previous: &Value,
    previous_keys: &[String],
    board: &Value,
    history: &Map<String, Value>,
    use_returning_history: bool,
) -> Vec<String> {
    let mut keys = plan_transition_match_existing(previous, previous_keys, board);
    let mut taken: HashSet<String> = keys.iter().flatten().cloned().collect();
    let new_tasks = board
        .get("tasks")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let titles: Vec<&str> = new_tasks
        .iter()
        .map(|t| t.get("title").and_then(Value::as_str).unwrap_or(""))
        .collect();
    let mut title_counts: HashMap<&str, usize> = HashMap::new();
    for &t in &titles {
        *title_counts.entry(t).or_insert(0) += 1;
    }
    let revision = board.get("revision").and_then(strict_i64).unwrap_or(0);
    let prev_rev = previous.get("revision").and_then(strict_i64);
    for (idx, &title) in titles.iter().enumerate() {
        if keys[idx].is_some() {
            continue;
        }
        let base = title_key(title);
        let mut chosen: Option<String> = None;
        if use_returning_history
            && !previous.is_null()
            && title_counts.get(title).copied().unwrap_or(0) == 1
        {
            let mut unavail = taken.clone();
            unavail.extend(previous_keys.iter().cloned());
            if let Some(pr) = prev_rev {
                chosen = returning_key(title, &unavail, pr, history);
            }
        }
        if chosen.is_none() && !taken.contains(&base) && !history.contains_key(&base) {
            chosen = Some(base);
        }
        let final_key = chosen.unwrap_or_else(|| unique_key(title, revision, idx));
        taken.insert(final_key.clone());
        keys[idx] = Some(final_key);
    }
    keys.into_iter().map(|k| k.unwrap_or_default()).collect()
}

pub fn apply_task_content(
    record: &mut Map<String, Value>,
    task: &Value,
    at: i64,
) -> Result<(), RpcError> {
    let task_title = task.get("title").and_then(Value::as_str).unwrap_or("");
    let rec_title = record
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    if rec_title != task_title {
        let mut former: Vec<String> = record
            .get("formerTitles")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .filter(|&t| t != task_title)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        if !former.iter().any(|t| t == &rec_title) {
            former.push(rec_title);
        }
        record.insert(
            "formerTitles".to_owned(),
            Value::Array(former.into_iter().map(Value::String).collect()),
        );
        record.insert("title".to_owned(), Value::String(task_title.to_owned()));
    }
    let task_status = task.get("status").and_then(Value::as_str).unwrap_or("");
    let rec_status = record.get("status").and_then(Value::as_str).unwrap_or("");
    if task_status == "completed"
        && (rec_status != "completed" || !record.contains_key("completedAt"))
    {
        record.insert("completedAt".to_owned(), Value::from(at));
    } else if task_status != "completed" {
        record.remove("completedAt");
    }
    record.insert("status".to_owned(), Value::String(task_status.to_owned()));
    if let Some(progress) = task.get("progress") {
        record.insert("progress".to_owned(), progress.clone());
    }
    let previous_blocker = record.get("blocker").cloned();
    let is_open = OPEN_STATUSES.contains(&task_status);
    if is_open {
        if let Some(blocker) = task.get("blocker") {
            record.insert("blocker".to_owned(), blocker.clone());
        } else {
            record.remove("blocker");
        }
    } else {
        record.remove("blocker");
    }
    let eff_blocker = if is_open {
        task.get("blocker").or(previous_blocker.as_ref())
    } else {
        previous_blocker.as_ref()
    };
    if let Some(bobj) = eff_blocker.and_then(Value::as_object) {
        if bobj.get("kind").and_then(Value::as_str) == Some("active_dispatch") {
            if let Some(aid) = bobj.get("assignmentId").and_then(Value::as_str) {
                if !aid.is_empty() {
                    record.insert("lastAssignmentId".to_owned(), Value::String(aid.to_owned()));
                }
            }
        }
    }
    if let Some(due) = task.get("due") {
        record.insert("due".to_owned(), due.clone());
        record.insert("dueAt".to_owned(), Value::from(due_ms(due)?));
    }
    Ok(())
}

pub fn apply_board(
    records: &mut Map<String, Value>,
    scope: &Value,
    previous: &Value,
    previous_keys: &[String],
    board: &Value,
    keys: &[String],
    touched: Option<&HashSet<String>>,
) -> Result<Vec<String>, RpcError> {
    let at = board.get("updatedAt").and_then(strict_i64).unwrap_or(0);
    let revision = board.get("revision").and_then(strict_i64).unwrap_or(0);
    let mut changed: HashSet<String> = HashSet::new();
    let mut before: HashMap<&str, &Value> = HashMap::new();
    if let Some(prev_tasks) = previous.get("tasks").and_then(Value::as_array) {
        for (k, t) in previous_keys.iter().zip(prev_tasks.iter()) {
            before.insert(k.as_str(), t);
        }
    }
    let tasks = board
        .get("tasks")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for (key, task) in keys.iter().zip(tasks.iter()) {
        if let Some(tset) = touched {
            if !tset.contains(key) {
                continue;
            }
        }
        if !records.contains_key(key) {
            let mut rec = Map::new();
            rec.insert("scope".to_owned(), scope.clone());
            rec.insert("key".to_owned(), Value::String(key.clone()));
            rec.insert(
                "title".to_owned(),
                task.get("title").cloned().unwrap_or(Value::Null),
            );
            rec.insert(
                "status".to_owned(),
                task.get("status").cloned().unwrap_or(Value::Null),
            );
            rec.insert("firstSeenAt".to_owned(), Value::from(at));
            rec.insert("firstSeenRevision".to_owned(), Value::from(revision));
            rec.insert("lastSeenAt".to_owned(), Value::from(at));
            rec.insert("lastSeenRevision".to_owned(), Value::from(revision));
            rec.insert("changedAt".to_owned(), Value::from(at));
            rec.insert("changedRevision".to_owned(), Value::from(revision));
            apply_task_content(&mut rec, task, at)?;
            records.insert(key.clone(), Value::Object(rec));
            changed.insert(key.clone());
            continue;
        }
        let existing = records.get(key).cloned().unwrap_or(Value::Null);
        let mut updated = existing.as_object().cloned().unwrap_or_default();
        updated.remove("departedAt");
        updated.remove("departedRevision");
        updated.remove("reason");
        apply_task_content(&mut updated, task, at)?;
        let prev_reason = before.get(key.as_str()).and_then(|b| b.get("reason"));
        if Value::Object(updated.clone()) != existing || task.get("reason") != prev_reason {
            updated.insert("lastSeenAt".to_owned(), Value::from(at));
            updated.insert("lastSeenRevision".to_owned(), Value::from(revision));
            updated.insert("changedAt".to_owned(), Value::from(at));
            updated.insert("changedRevision".to_owned(), Value::from(revision));
            records.insert(key.clone(), Value::Object(updated));
            changed.insert(key.clone());
        }
    }
    let present: HashSet<&str> = keys.iter().map(String::as_str).collect();
    let prev_at = previous.get("updatedAt").and_then(strict_i64).unwrap_or(0);
    let prev_rev = previous.get("revision").and_then(strict_i64).unwrap_or(0);
    for (key, task) in before {
        if present.contains(key) {
            continue;
        }
        if let Some(tset) = touched {
            if !tset.contains(key) {
                continue;
            }
        }
        let mut rec = match records.get(key) {
            None => {
                let mut r = Map::new();
                r.insert("scope".to_owned(), scope.clone());
                r.insert("key".to_owned(), Value::String(key.to_owned()));
                r.insert(
                    "title".to_owned(),
                    task.get("title").cloned().unwrap_or(Value::Null),
                );
                r.insert(
                    "status".to_owned(),
                    task.get("status").cloned().unwrap_or(Value::Null),
                );
                r.insert("firstSeenAt".to_owned(), Value::from(prev_at));
                r.insert("firstSeenRevision".to_owned(), Value::from(prev_rev));
                r.insert("lastSeenAt".to_owned(), Value::from(prev_at));
                r.insert("lastSeenRevision".to_owned(), Value::from(prev_rev));
                r.insert("changedAt".to_owned(), Value::from(prev_at));
                r.insert("changedRevision".to_owned(), Value::from(prev_rev));
                apply_task_content(&mut r, task, prev_at)?;
                r
            }
            Some(existing) if existing.get("departedAt").is_some() => continue,
            Some(existing) => existing.as_object().cloned().unwrap_or_default(),
        };
        apply_task_content(&mut rec, task, prev_at)?;
        if task.get("status").and_then(Value::as_str) == Some("cancelled") {
            if let Some(reason) = task.get("reason") {
                rec.insert("reason".to_owned(), reason.clone());
            } else {
                rec.remove("reason");
            }
        } else {
            rec.remove("reason");
        }
        rec.insert("lastSeenAt".to_owned(), Value::from(prev_at));
        rec.insert("lastSeenRevision".to_owned(), Value::from(prev_rev));
        rec.insert("departedAt".to_owned(), Value::from(at));
        rec.insert("departedRevision".to_owned(), Value::from(revision));
        rec.insert("changedAt".to_owned(), Value::from(at));
        rec.insert("changedRevision".to_owned(), Value::from(revision));
        records.insert(key.to_owned(), Value::Object(rec));
        changed.insert(key.to_owned());
    }
    let mut out: Vec<String> = changed.into_iter().collect();
    out.sort();
    Ok(out)
}

pub type FoldBoardsResult = (Map<String, Value>, Option<Vec<String>>);

pub fn fold_boards(scope: &Value, boards: &[Value]) -> Result<FoldBoardsResult, RpcError> {
    let mut records = Map::new();
    let mut previous = Value::Null;
    let mut previous_keys: Option<Vec<String>> = None;
    for board in boards {
        let prev_keys_slice: &[String] = previous_keys.as_deref().unwrap_or(&[]);
        let keys = plan_transition_in_memory(&previous, prev_keys_slice, board, &records, true);
        apply_board(
            &mut records,
            scope,
            &previous,
            prev_keys_slice,
            board,
            &keys,
            None,
        )?;
        previous = board.clone();
        previous_keys = Some(keys);
    }
    Ok((records, previous_keys))
}

fn parse_json_or_pass(val: Option<&Value>) -> Option<Value> {
    let v = val?;
    if let Some(s) = v.as_str() {
        serde_json::from_str::<Value>(s).ok()
    } else {
        Some(v.clone())
    }
}

/// Replay `boards_from_rounds` (note: schema validation of each `progressRequest` stays verified by caller or basic shape checks).
pub fn boards_from_rounds_candidates(rounds: &[Value]) -> Vec<Value> {
    let mut boards: Vec<Value> = Vec::new();
    for entry in rounds {
        let Some(name) = entry.get("toolName").and_then(Value::as_str) else {
            continue;
        };
        if name != "update_task_progress" && name != "todo_write" {
            continue;
        }
        let Some(arguments) = parse_json_or_pass(entry.get("toolArgs")) else {
            continue;
        };
        if !arguments.is_object() {
            continue;
        }
        let at_val = entry
            .get("tEnd")
            .filter(|v| is_truthy(v))
            .or_else(|| entry.get("tStart"));
        let Some(at) = at_val.and_then(strict_i64).filter(|&v| v >= 0) else {
            continue;
        };
        let mut revision: Option<Value> = None;
        if let Some(results) = entry.get("results").and_then(Value::as_array) {
            for res in results {
                if let Some(hint) = res.get("coordinatorProgress").and_then(Value::as_object) {
                    revision = hint.get("revision").cloned();
                }
            }
        }
        if name == "update_task_progress" {
            let Some(content) = parse_json_or_pass(entry.get("toolContent")) else {
                continue;
            };
            let Some(cobj) = content.as_object() else {
                continue;
            };
            let details = cobj.get("details").and_then(Value::as_object);
            let committed_error = cobj.get("code").and_then(Value::as_str)
                == Some("task_board_post_commit_failure")
                && details.and_then(|d| d.get("committed")) == Some(&Value::Bool(true))
                && revision.is_some();
            if cobj.get("changed") != Some(&Value::Bool(true)) && !committed_error {
                continue;
            }
            if revision.is_none() {
                revision = cobj.get("revision").cloned();
            }
        }
        let Some(rev) = revision.as_ref().and_then(strict_i64).filter(|&r| r >= 1) else {
            continue;
        };
        if let Some(last) = boards.last() {
            let last_rev = last.get("revision").and_then(strict_i64).unwrap_or(0);
            if rev <= last_rev {
                if rev != 1 {
                    continue;
                }
                boards.clear();
            }
        }
        let previous = boards.last().cloned().unwrap_or(Value::Null);
        let request = if name == "todo_write" {
            let todos = arguments
                .get("todos")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let explanation = arguments
                .get("explanation")
                .and_then(Value::as_str)
                .unwrap_or("");
            match board_from_plan(&previous, &todos, explanation) {
                Ok(Some(r)) => r,
                _ => continue,
            }
        } else {
            if arguments.get("changes").is_some() {
                let expected_rev = if previous.is_null() {
                    1
                } else {
                    previous.get("revision").and_then(strict_i64).unwrap_or(0) + 1
                };
                if rev != expected_rev {
                    continue;
                }
            }
            match board_from_update(&previous, &arguments) {
                Ok(r) => r,
                Err(_) => continue,
            }
        };
        // Basic structural sanity matching progressRequest before schema check
        if !request.get("summary").is_some_and(Value::is_string)
            || !request.get("tasks").is_some_and(Value::is_array)
        {
            continue;
        }
        boards.push(json!({
            "revision": rev,
            "updatedAt": at,
            "summary": request["summary"],
            "tasks": request["tasks"],
            "_request": request,
        }));
    }
    boards
}

pub fn task_texts(record: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for field in ["title", "progress", "reason"] {
        if let Some(s) = record.get(field).and_then(Value::as_str) {
            if seen.insert(s.to_owned()) {
                out.push(s.to_owned());
            }
        }
    }
    out
}

fn translations_map(translation: Option<&Value>, target: &str) -> HashMap<String, String> {
    let Some(tr) = translation.and_then(Value::as_object) else {
        return HashMap::new();
    };
    if tr.get("target").and_then(Value::as_str) != Some(target) {
        return HashMap::new();
    }
    let mut map = HashMap::new();
    if let Some(texts) = tr.get("texts").and_then(Value::as_array) {
        for entry in texts {
            if let (Some(src), Some(txt)) = (
                entry.get("source").and_then(Value::as_str),
                entry.get("text").and_then(Value::as_str),
            ) {
                map.insert(src.to_owned(), txt.to_owned());
            }
        }
    }
    map
}

pub fn translate_record(record: &mut Value, target: &str, known: &HashMap<String, String>) {
    let texts: Vec<Value> = task_texts(record)
        .into_iter()
        .filter_map(|src| {
            known
                .get(&src)
                .map(|txt| json!({"source": src, "text": txt}))
        })
        .collect();
    if let Some(obj) = record.as_object_mut() {
        if texts.is_empty() {
            obj.remove("translation");
        } else {
            obj.insert(
                "translation".to_owned(),
                json!({"target": target, "texts": texts}),
            );
        }
    }
}

pub fn carry_translation(
    record: &mut Value,
    stored: Option<&Value>,
    board_translation: Option<&Value>,
    target: Option<&str>,
) {
    let eff_target = match target {
        Some(t) => Some(t.to_owned()),
        None => stored
            .and_then(|s| s.get("target"))
            .and_then(Value::as_str)
            .map(str::to_owned),
    };
    let Some(t) = eff_target else {
        if let Some(obj) = record.as_object_mut() {
            obj.remove("translation");
        }
        return;
    };
    let mut known = translations_map(stored, &t);
    for (k, v) in translations_map(board_translation, &t) {
        known.insert(k, v);
    }
    translate_record(record, &t, &known);
}

pub fn is_indexed(row: Option<&Value>, committed: &Value) -> bool {
    let Some(row) = row.filter(|v| !v.is_null()) else {
        return false;
    };
    let row_rev = row.get("changedRevision").and_then(strict_i64);
    let com_rev = committed.get("changedRevision").and_then(strict_i64);
    if row_rev != com_rev {
        return row_rev > com_rev;
    }
    let strip = |v: &Value| {
        let mut m = v.as_object().cloned().unwrap_or_default();
        m.remove("translation");
        m
    };
    strip(row) == strip(committed)
}

/// Reconcile the indexed history with one committed board head.
pub fn committed_history_records<'a>(
    head: &'a Map<String, Value>,
    mut indexed: BTreeMap<String, Value>,
    board_keys: Option<&[Value]>,
) -> Vec<(Value, Option<&'a Value>)> {
    let Some(board) = head.get("board") else {
        return Vec::new();
    };
    let board_revision = board["revision"].as_i64().unwrap_or(0);
    indexed.retain(|_, record| record["changedRevision"].as_i64().unwrap_or(0) <= board_revision);
    if let Some(delta) = head.get("historyDelta").and_then(Value::as_array) {
        for record in delta {
            if let Some(key) = record["key"].as_str() {
                if !is_indexed(indexed.get(key), record) {
                    indexed.insert(key.to_owned(), record.clone());
                }
            }
        }
    }
    let planned_keys: Vec<Value>;
    let keys = if let Some(keys) = board_keys.or_else(|| {
        head.get("taskKeys")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
    }) {
        keys
    } else {
        planned_keys = plan_transition_in_memory(&Value::Null, &[], board, &Map::new(), false)
            .into_iter()
            .map(Value::String)
            .collect();
        &planned_keys
    };
    let board_tasks = board["tasks"].as_array().map_or(&[][..], Vec::as_slice);
    let mut on_board: BTreeMap<_, _> = keys
        .iter()
        .zip(board_tasks)
        .filter_map(|(key, task)| key.as_str().map(|key| (key.to_owned(), task)))
        .collect();
    let updated_at = board["updatedAt"].as_i64().unwrap_or(0);
    let mut records: Vec<_> = indexed
        .into_iter()
        .map(|(key, record)| (record, on_board.remove(&key)))
        .collect();
    for (key, task) in on_board {
        let first_seen = json!({
            "key":key,"title":task["title"],"status":task["status"],
            "firstSeenAt":updated_at,"lastSeenAt":updated_at,"changedAt":updated_at,
        });
        records.push((first_seen, Some(task)));
    }
    records
}

pub fn due_outcome(entry: &Value, now_ms: i64) -> Option<&'static str> {
    let due_at = entry.get("dueAt").and_then(strict_i64)?;
    let status = entry.get("status").and_then(Value::as_str).unwrap_or("");
    if status == "cancelled" {
        return Some("withdrawn");
    }
    if status == "completed" {
        let completed_at = entry
            .get("completedAt")
            .or_else(|| entry.get("changedAt"))
            .and_then(strict_i64)
            .unwrap_or(0);
        return Some(if completed_at <= due_at {
            "met"
        } else {
            "missed"
        });
    }
    Some(if now_ms > due_at { "missed" } else { "open" })
}

pub fn build_history_entry(
    record: &Value,
    board: Option<&Value>,
    task: Option<&Value>,
    now_ms: i64,
) -> Result<Value, RpcError> {
    let mut entry = Map::new();
    for name in [
        "key",
        "title",
        "formerTitles",
        "status",
        "progress",
        "reason",
        "blocker",
        "due",
        "dueAt",
        "firstSeenAt",
        "lastSeenAt",
        "changedAt",
        "departedAt",
        "completedAt",
        "lastAssignmentId",
    ] {
        if let Some(val) = record.get(name) {
            entry.insert(name.to_owned(), val.clone());
        }
    }
    if let Some(t) = task {
        let updated_at = board
            .and_then(|b| b.get("updatedAt"))
            .and_then(strict_i64)
            .unwrap_or(0);
        apply_task_content(&mut entry, t, updated_at)?;
        if let Some(reason) = t.get("reason") {
            entry.insert("reason".to_owned(), reason.clone());
        } else {
            entry.remove("reason");
        }
        if t.get("blocker").is_none() {
            entry.remove("blocker");
        }
        entry.remove("departedAt");
        entry.insert("lastSeenAt".to_owned(), Value::from(updated_at));
    } else if let Some(tr) = record.get("translation") {
        entry.insert("translation".to_owned(), tr.clone());
    }
    entry.insert("onBoard".to_owned(), Value::Bool(task.is_some()));
    let status = entry.get("status").and_then(Value::as_str).unwrap_or("");
    entry.insert(
        "dropped".to_owned(),
        Value::Bool(task.is_none() && OPEN_STATUSES.contains(&status)),
    );
    let val_tmp = Value::Object(entry);
    let outcome = due_outcome(&val_tmp, now_ms);
    let mut entry = match val_tmp {
        Value::Object(m) => m,
        _ => unreachable!(),
    };
    if let Some(o) = outcome {
        entry.insert("dueOutcome".to_owned(), Value::String(o.to_owned()));
    }
    Ok(Value::Object(entry))
}

fn entry_group(entry: &Value) -> &str {
    if entry.get("dropped") == Some(&Value::Bool(true)) {
        "dropped"
    } else {
        entry.get("status").and_then(Value::as_str).unwrap_or("")
    }
}

fn re_history_cursor() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(\d+)\.(\d+)\.([0-9a-f]{32})\.([0-9a-f]{16})$").expect("valid"))
}

fn history_fingerprint(group: Option<&str>, needle: &str) -> String {
    digest_parts(&[
        Value::String("history-page".to_owned()),
        Value::String(group.unwrap_or("").to_owned()),
        Value::String(needle.to_owned()),
    ])[..16]
        .to_owned()
}

pub fn validate_history_query(
    groups: &[String],
    group: Option<&str>,
    query: &Value,
    cursor: &Value,
) -> Result<Value, RpcError> {
    if let Some(g) = group {
        if !groups.iter().any(|x| x == g) {
            return Err(RpcError::value(format!(
                "group must be one of {}",
                groups.join(", ")
            )));
        }
    }
    let Some(q_str) = query.as_str() else {
        return Err(RpcError::value("q must be text"));
    };
    let needle = collapse_ws(q_str).to_lowercase();
    let after = if is_truthy(cursor) {
        let Some(cur_str) = cursor.as_str() else {
            return Err(RpcError::value(
                "cursor does not belong to this history query",
            ));
        };
        let Some(caps) = re_history_cursor().captures(cur_str) else {
            return Err(RpcError::value(
                "cursor does not belong to this history query",
            ));
        };
        if caps[4] != history_fingerprint(group, &needle) {
            return Err(RpcError::value(
                "cursor does not belong to this history query",
            ));
        }
        let rank: i64 = caps[1].parse().unwrap_or(0);
        let neg_changed: i64 = -caps[2].parse::<i64>().unwrap_or(0);
        let key = caps[3].to_owned();
        json!([rank, neg_changed, key])
    } else {
        Value::Null
    };
    Ok(json!({
        "needle": needle,
        "after": after,
    }))
}

#[allow(clippy::too_many_arguments)]
pub fn build_history_page(
    groups: &[String],
    page_size: usize,
    project_path: &str,
    conversation_id: &Value,
    binding_revision: &Value,
    recorded: bool,
    translation: Option<&Value>,
    entries: Vec<Value>,
    group: Option<&str>,
    needle: &str,
    after: Option<(i64, i64, String)>,
) -> Value {
    let rank_map: HashMap<&str, i64> = groups
        .iter()
        .enumerate()
        .map(|(i, g)| (g.as_str(), i as i64))
        .collect();
    let mut shown_as: HashMap<String, String> = HashMap::new();
    if let Some(texts) = translation
        .and_then(|t| t.get("texts"))
        .and_then(Value::as_array)
    {
        for item in texts {
            if let (Some(src), Some(txt)) = (
                item.get("source").and_then(Value::as_str),
                item.get("text").and_then(Value::as_str),
            ) {
                shown_as.insert(src.to_owned(), txt.to_owned());
            }
        }
    }
    let filtered: Vec<Value> = if needle.is_empty() {
        entries
    } else {
        entries
            .into_iter()
            .filter(|entry| {
                let mut written: Vec<&str> = Vec::new();
                written.push(entry.get("title").and_then(Value::as_str).unwrap_or(""));
                written.push(entry.get("progress").and_then(Value::as_str).unwrap_or(""));
                written.push(entry.get("reason").and_then(Value::as_str).unwrap_or(""));
                if let Some(former) = entry.get("formerTitles").and_then(Value::as_array) {
                    for f in former {
                        if let Some(s) = f.as_str() {
                            written.push(s);
                        }
                    }
                }
                if written.iter().any(|t| t.to_lowercase().contains(needle)) {
                    return true;
                }
                if let Some(own) = entry
                    .get("translation")
                    .and_then(|tr| tr.get("texts"))
                    .and_then(Value::as_array)
                {
                    if own.iter().any(|item| {
                        item.get("text")
                            .and_then(Value::as_str)
                            .is_some_and(|t| t.to_lowercase().contains(needle))
                    }) {
                        return true;
                    }
                }
                written.iter().any(|t| {
                    shown_as
                        .get(*t)
                        .is_some_and(|tr| tr.to_lowercase().contains(needle))
                })
            })
            .collect()
    };
    let mut counts = Map::new();
    for g in groups {
        counts.insert(g.clone(), Value::from(0));
    }
    for entry in &filtered {
        let g = entry_group(entry);
        if let Some(c) = counts.get_mut(g) {
            let next = c.as_i64().unwrap_or(0) + 1;
            *c = Value::from(next);
        }
    }
    let mut scoped: Vec<Value> = match group {
        Some(g) => filtered
            .into_iter()
            .filter(|e| entry_group(e) == g)
            .collect(),
        None => filtered,
    };
    let order_key = |entry: &Value| -> (i64, i64, String) {
        let r = rank_map.get(entry_group(entry)).copied().unwrap_or(0);
        let ch = entry.get("changedAt").and_then(strict_i64).unwrap_or(0);
        let k = entry
            .get("key")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        (r, -ch, k)
    };
    scoped.sort_by_key(order_key);
    if let Some(after_key) = after {
        scoped.retain(|e| order_key(e) > after_key);
    }
    let has_more = scoped.len() > page_size;
    let page_tasks: Vec<Value> = scoped.into_iter().take(page_size).collect();
    let next_cursor = if has_more {
        page_tasks.last().map(|last| {
            let (rank, neg_changed, key) = order_key(last);
            Value::String(format!(
                "{rank}.{}.{key}.{}",
                -neg_changed,
                history_fingerprint(group, needle)
            ))
        })
    } else {
        None
    };
    let mut page = Map::new();
    page.insert(
        "projectPath".to_owned(),
        Value::String(project_path.to_owned()),
    );
    page.insert("conversationId".to_owned(), conversation_id.clone());
    page.insert("bindingRevision".to_owned(), binding_revision.clone());
    page.insert("recorded".to_owned(), Value::Bool(recorded));
    page.insert("counts".to_owned(), Value::Object(counts));
    page.insert("tasks".to_owned(), Value::Array(page_tasks));
    page.insert(
        "nextCursor".to_owned(),
        next_cursor.clone().unwrap_or(Value::Null),
    );
    page.insert(
        "coverage".to_owned(),
        Value::String(
            if next_cursor.is_some() {
                "page"
            } else {
                "complete"
            }
            .to_owned(),
        ),
    );
    if let Some(tr) = translation.filter(|v| is_truthy(v)) {
        page.insert("translation".to_owned(), tr.clone());
    }
    Value::Object(page)
}

// ── coordinator_report_links pure helpers ──────────────────────────────

pub fn report_links_prefix(owner: i64, project_path: &str, coordinator_id: &str) -> String {
    let d = digest_parts(&[
        Value::String(project_path.to_owned()),
        Value::String(coordinator_id.to_owned()),
    ]);
    format!("{owner}:{d}:")
}

pub fn resolve_report_tasks_pure(known: &[Value], titles: &[String]) -> (Vec<Value>, Vec<String>) {
    let mut wanted = Vec::new();
    let mut seen_w = HashSet::new();
    for t in titles {
        let trimmed = t.trim();
        if !trimmed.is_empty() && seen_w.insert(trimmed.to_owned()) {
            wanted.push(trimmed.to_owned());
        }
    }
    if wanted.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let mut sorted: Vec<&Value> = known.iter().collect();
    sorted.sort_by_key(|entry| {
        let on_board = entry.get("onBoard").is_some_and(is_truthy);
        let changed = entry.get("changedAt").and_then(strict_i64).unwrap_or(0);
        (!on_board, -changed)
    });
    let norm = |s: &str| collapse_ws(s).to_lowercase();
    let mut found_keys: Vec<String> = Vec::new();
    let mut found_map: HashMap<String, Value> = HashMap::new();
    let mut missing = Vec::new();
    for title in wanted {
        let exact = sorted.iter().copied().find(|entry| {
            entry.get("title").and_then(Value::as_str) == Some(title.as_str())
                || entry
                    .get("formerTitles")
                    .and_then(Value::as_array)
                    .is_some_and(|a| a.iter().any(|f| f.as_str() == Some(title.as_str())))
        });
        let matched = exact.or_else(|| {
            let nt = norm(&title);
            sorted.iter().copied().find(|entry| {
                let t0 = entry.get("title").and_then(Value::as_str).unwrap_or("");
                if norm(t0) == nt {
                    return true;
                }
                entry
                    .get("formerTitles")
                    .and_then(Value::as_array)
                    .is_some_and(|a| a.iter().filter_map(Value::as_str).any(|f| norm(f) == nt))
            })
        });
        match matched {
            None => missing.push(title),
            Some(entry) => {
                let k = entry
                    .get("key")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                if !found_map.contains_key(&k) {
                    found_keys.push(k.clone());
                    found_map.insert(
                        k.clone(),
                        json!({
                            "key": k,
                            "title": entry.get("title").cloned().unwrap_or(Value::Null),
                        }),
                    );
                }
            }
        }
    }
    let found = found_keys
        .into_iter()
        .filter_map(|k| found_map.remove(&k))
        .collect();
    (found, missing)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn committed_history_keeps_legacy_board_task_identity() {
        let head = json!({
            "board":{"revision":1,"updatedAt":17,
                "tasks":[{"title":"Legacy board title","status":"completed"}]},
        });
        let records = committed_history_records(head.as_object().unwrap(), BTreeMap::new(), None);
        let [(record, Some(task))] = records.as_slice() else {
            panic!("{records:?}")
        };
        assert_eq!(record["key"], title_key("Legacy board title"));
        assert_eq!(record["title"], task["title"]);
        assert_eq!(record["changedAt"], 17);
    }

    #[test]
    fn sequence_matcher_rename_preserves_identity() {
        let scope =
            json!({"owner": 1, "projectPath": "/p", "coordinatorId": "c1", "bindingRevision": 1});
        let b1 = json!({
            "revision": 1,
            "updatedAt": 1000,
            "summary": "S",
            "tasks": [
                {"title": "Keep A", "status": "completed"},
                {"title": "Draft report", "status": "in_progress"},
                {"title": "Keep C", "status": "pending"}
            ]
        });
        let b2 = json!({
            "revision": 2,
            "updatedAt": 2000,
            "summary": "S",
            "tasks": [
                {"title": "Keep A", "status": "completed"},
                {"title": "Finalize report", "status": "in_progress"},
                {"title": "Keep C", "status": "pending"}
            ]
        });
        let (records, keys) = fold_boards(&scope, &[b1, b2]).unwrap();
        let keys = keys.unwrap();
        assert_eq!(keys[1], title_key("Draft report"));
        assert_eq!(records[&keys[1]]["title"], "Finalize report");
        assert_eq!(records[&keys[1]]["formerTitles"], json!(["Draft report"]));
    }
}
