//! Coordinator task history identity, folding, transcript replay, pagination
//! (`packages/tofu-front-rs/host/src/routes/conversations.rs`), and report links
//! (`packages/tofu-front-rs/host/src/routes/conversations.rs`).

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::commitments::due_ms;
use crate::error::RpcError;
use crate::progress::{board_from_plan, board_from_update, same_task_except_title};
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

fn positions_by_title(tasks: &[Value]) -> HashMap<&str, VecDeque<usize>> {
    let mut positions = HashMap::<_, VecDeque<_>>::new();
    for (idx, task) in tasks.iter().enumerate() {
        let title = task.get("title").and_then(Value::as_str).unwrap_or("");
        positions.entry(title).or_default().push_back(idx);
    }
    positions
}

/// Phase 1 of `plan_transition`: exact title match + SequenceMatcher single-edit rename match.
/// Returns `Vec<Option<String>>` of matched keys in board order.
pub fn plan_transition_match_existing(
    previous: &Value,
    previous_keys: &[String],
    board: &Value,
) -> Vec<Option<String>> {
    let old = previous
        .get("tasks")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    let new = board
        .get("tasks")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    let mut keys: Vec<Option<String>> = vec![None; new.len()];
    let mut matched_old = vec![false; old.len()];
    let mut old_titles = positions_by_title(old);
    let new_titles = positions_by_title(new);
    for (title, positions) in &new_titles {
        let Some(slots) = old_titles.get_mut(title) else {
            continue;
        };
        // Reserve unchanged rows first so pruning a namesake cannot transfer
        // its key and Worker history to a surviving task.
        if slots.len() > 1 || positions.len() > 1 {
            let mut exact = HashMap::<&Value, VecDeque<usize>>::new();
            for &idx in positions {
                exact.entry(&new[idx]).or_default().push_back(idx);
            }
            slots.retain(|&old_idx| {
                let Some(idx) = exact.get_mut(&old[old_idx]).and_then(VecDeque::pop_front) else {
                    return true;
                };
                keys[idx] = previous_keys.get(old_idx).cloned();
                matched_old[old_idx] = true;
                false
            });
        }
        for &idx in positions {
            if keys[idx].is_none() {
                if let Some(old_idx) = slots.pop_front() {
                    matched_old[old_idx] = true;
                    keys[idx] = previous_keys.get(old_idx).cloned();
                }
            }
        }
    }
    // Content-preserving renames: an unmatched open old row and an unmatched
    // open new row with a different title whose non-title fields are identical
    // keep the same history key. This covers duplicate-title open rows renamed
    // to a distinct title while a namesake keeps the old title. Terminal rows
    // are deliberately excluded so unrelated finished tasks never merge history
    // (terminal renames keep the existing single-edit SequenceMatcher rule);
    // pair only when the match is unambiguous (equal candidate groups), never a
    // 2-to-1 guess.
    let is_open = |row: &Value| {
        OPEN_STATUSES.contains(&row.get("status").and_then(Value::as_str).unwrap_or(""))
    };
    for old_idx in 0..old.len() {
        if matched_old[old_idx] || !is_open(&old[old_idx]) {
            continue;
        }
        let old_title = old[old_idx]
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("");
        let Some(old_key) = previous_keys.get(old_idx) else {
            continue;
        };
        let candidates: Vec<usize> = (0..new.len())
            .filter(|&new_idx| {
                keys[new_idx].is_none()
                    && is_open(&new[new_idx])
                    && old_title
                        != new[new_idx]
                            .get("title")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                    && same_task_except_title(&old[old_idx], &new[new_idx])
            })
            .collect();
        let Some(&first_candidate) = candidates.first() else {
            continue;
        };
        let unambiguous = candidates.iter().all(|&new_idx| {
            let new_title = new[new_idx]
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("");
            let reciprocal = (0..old.len())
                .filter(|&other| {
                    !matched_old[other]
                        && is_open(&old[other])
                        && old[other]
                            .get("title")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            != new_title
                        && same_task_except_title(&old[other], &new[new_idx])
                })
                .count();
            reciprocal == candidates.len()
        });
        if unambiguous {
            keys[first_candidate] = Some(old_key.clone());
            matched_old[old_idx] = true;
        }
    }
    let has_removed = old_titles.keys().any(|t| !new_titles.contains_key(t));
    let has_added = new_titles.keys().any(|t| !old_titles.contains_key(t));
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
                .filter(|&idx| !new_titles.contains_key(a[idx]))
                .collect();
            let added: Vec<usize> = (j1..j2)
                .filter(|&idx| !old_titles.contains_key(b[idx]))
                .collect();
            if removed.len() != 1 || added.len() != 1 {
                continue;
            }
            if keys[added[0]].is_some() || matched_old[removed[0]] {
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
            return Err(crate::error::value(format!(
                "group must be one of {}",
                groups.join(", ")
            )));
        }
    }
    let Some(q_str) = query.as_str() else {
        return Err(crate::error::value("q must be text"));
    };
    let needle = collapse_ws(q_str).to_lowercase();
    let after = if is_truthy(cursor) {
        let Some(cur_str) = cursor.as_str() else {
            return Err(crate::error::value(
                "cursor does not belong to this history query",
            ));
        };
        let Some(caps) = re_history_cursor().captures(cur_str) else {
            return Err(crate::error::value(
                "cursor does not belong to this history query",
            ));
        };
        if caps[4] != history_fingerprint(group, &needle) {
            return Err(crate::error::value(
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
    fn committed_history_keeps_legacy_board_task_identity_and_reconciles_deltas() {
        let head = json!({
            "board": {
                "revision": 2,
                "updatedAt": 17,
                "tasks": [{"title": "Legacy board title", "status": "completed"}]
            },
            "historyDelta": [
                {"key": "k_old", "title": "Old", "status": "cancelled", "changedRevision": 2}
            ]
        });
        let mut indexed = BTreeMap::new();
        indexed.insert(
            "k_future".to_owned(),
            json!({"key": "k_future", "title": "Future", "changedRevision": 99}),
        );
        let records = committed_history_records(head.as_object().unwrap(), indexed, None);
        // k_future (> board_revision) is dropped; k_old from historyDelta + legacy on-board task kept.
        assert_eq!(records.len(), 2);
        let delta_row = records.iter().find(|(r, _)| r["key"] == "k_old").unwrap();
        assert!(delta_row.1.is_none());
        let legacy_row = records
            .iter()
            .find(|(r, _)| r["key"] == title_key("Legacy board title"))
            .unwrap();
        assert_eq!(legacy_row.0["title"], "Legacy board title");
        assert_eq!(legacy_row.1.unwrap()["status"], "completed");
        assert_eq!(legacy_row.0["changedAt"], 17);

        // is_indexed ignores translation-only differences and honors higher changedRevision.
        let committed = json!({"key": "k1", "title": "A", "changedRevision": 3});
        assert!(!is_indexed(None, &committed));
        assert!(is_indexed(
            Some(
                &json!({"key": "k1", "title": "A", "changedRevision": 3, "translation": {"target": "zh"}})
            ),
            &committed
        ));
        assert!(is_indexed(
            Some(&json!({"key": "k1", "changedRevision": 4})),
            &committed
        ));
        assert!(!is_indexed(
            Some(&json!({"key": "k1", "changedRevision": 2})),
            &committed
        ));
    }

    #[test]
    fn pruning_orphan_preserves_the_live_same_title_task_key() {
        let scope =
            json!({"owner": 1, "projectPath": "/p", "coordinatorId": "c1", "bindingRevision": 1});
        let before = json!({
            "revision": 1, "updatedAt": 1000, "summary": "Verify builds",
            "tasks": [
                {"title": "Build", "status": "in_progress", "blocker": {"kind": "active_dispatch", "assignmentId": "failed"}},
                {"title": "Build", "status": "in_progress", "blocker": {"kind": "active_dispatch", "assignmentId": "live"}}
            ]
        });
        let (mut after, summary) = crate::progress::board_from_update_with_orphans(
            &before,
            &json!({"prune_orphaned_dispatches": true}),
            Some(&HashSet::from(["failed".to_owned()])),
        )
        .unwrap();
        assert_eq!(summary.cancelled_orphaned, 1);
        // The orphan becomes an accountable cancelled row with a generated
        // reason on this board; it does not silently leave as a dropped row.
        let failed_row = after["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["status"] == "cancelled")
            .unwrap();
        assert!(failed_row["reason"]
            .as_str()
            .is_some_and(|r| r.contains("orphaned dispatch failed")));
        after["revision"] = json!(2);
        after["updatedAt"] = json!(2000);

        let live_key = unique_key("Build", 1, 1);
        let (mut records, keys) = fold_boards(&scope, &[before.clone(), after.clone()]).unwrap();
        let failed_before_prune = &records[&title_key("Build")];
        assert_eq!(failed_before_prune["status"], "cancelled");
        assert!(failed_before_prune.get("departedRevision").is_none());
        assert_eq!(
            keys.clone().unwrap(),
            [title_key("Build"), live_key.clone()]
        );

        // The next update may prune the now-terminal cancelled row; task_history
        // records a cancelled departure carrying the generated reason, never a
        // dropped open row and never an empty reason.
        let (mut after_prune, prune_summary) = crate::progress::board_from_update_with_orphans(
            &after,
            &json!({"prune_terminal": true}),
            None,
        )
        .unwrap();
        assert_eq!(prune_summary.pruned_terminal, 1);
        after_prune["revision"] = json!(3);
        after_prune["updatedAt"] = json!(3000);
        let (folded, final_keys) =
            fold_boards(&scope, &[before, after, after_prune.clone()]).unwrap();
        records = folded;
        let failed = &records[&title_key("Build")];
        let live = &records[&live_key];
        assert_eq!(final_keys.unwrap(), vec![live_key.clone()]);
        assert_eq!(failed["departedRevision"], 3);
        assert_eq!(failed["status"], "cancelled");
        assert_eq!(failed["lastAssignmentId"], "failed");
        assert!(
            failed["reason"]
                .as_str()
                .is_some_and(|r| r.contains("orphaned dispatch failed")),
            "departed cancelled record must keep its reason: {failed}"
        );
        let failed_entry = build_history_entry(failed, None, None, 4000).unwrap();
        assert_eq!(failed_entry["onBoard"], false);
        assert_eq!(failed_entry["dropped"], false);
        assert!(failed_entry["reason"]
            .as_str()
            .is_some_and(|r| !r.trim().is_empty()));
        assert!(live.get("departedRevision").is_none());
        assert_eq!(live["lastAssignmentId"], "live");
    }

    #[test]
    fn unchanged_namesakes_keep_their_keys_before_edited_rows_are_matched() {
        let running = json!({"title": "Build", "status": "in_progress"});
        let completed = json!({"title": "Build", "status": "completed"});
        let before = json!({"tasks": [running, running, completed]});
        let after = json!({"tasks": [
            {"title": "Build", "status": "cancelled", "reason": "Obsolete"},
            running, running
        ]});
        let keys = ["first", "second", "third"].map(String::from);
        assert_eq!(
            plan_transition_match_existing(&before, &keys, &after),
            ["third", "first", "second"].map(|key| Some(key.to_owned()))
        );
    }

    #[test]
    fn sequence_matcher_rename_departure_and_returning_recreation_preserve_identity() {
        let scope =
            json!({"owner": 1, "projectPath": "/p", "coordinatorId": "c1", "bindingRevision": 1});
        assert!(progress_head_key(1, "/p").starts_with("1:"));
        assert!(scope_prefix(&scope).starts_with("1:"));

        let b1 = json!({
            "revision": 1,
            "updatedAt": 1000,
            "summary": "S",
            "tasks": [
                {"title": "Keep A", "status": "completed"},
                {"title": "Draft report", "status": "in_progress", "blocker": {"kind": "active_dispatch", "assignmentId": "a1"}},
                {"title": "Keep C", "status": "pending"},
                {"title": "Temp task", "status": "cancelled", "reason": "paused"}
            ]
        });
        // Revision 2 renames "Draft report" -> "Finalize report" (bounded by Keep A & Keep C)
        // and removes "Temp task" cleanly after Keep C.
        let b2 = json!({
            "revision": 2,
            "updatedAt": 2000,
            "summary": "S",
            "tasks": [
                {"title": "Keep A", "status": "completed"},
                {"title": "Finalize report", "status": "completed", "due": "2026-12-01T00:00:00Z"},
                {"title": "Keep C", "status": "pending"}
            ]
        });
        // Revision 3 recreates "Temp task" -> returning_key restores its departed identity!
        let b3 = json!({
            "revision": 3,
            "updatedAt": 3000,
            "summary": "S",
            "tasks": [
                {"title": "Keep A", "status": "completed"},
                {"title": "Finalize report", "status": "completed"},
                {"title": "Keep C", "status": "pending"},
                {"title": "Temp task", "status": "pending"}
            ]
        });
        let (records, keys) = fold_boards(&scope, &[b1, b2, b3]).unwrap();
        let keys = keys.unwrap();
        assert_eq!(keys[1], title_key("Draft report"));
        assert_eq!(records[&keys[1]]["title"], "Finalize report");
        assert_eq!(records[&keys[1]]["formerTitles"], json!(["Draft report"]));
        assert_eq!(records[&keys[1]]["lastAssignmentId"], "a1");
        assert_eq!(records[&keys[1]]["completedAt"], 2000);
        // Returned task reuses original key and clears departedAt/departedRevision.
        assert_eq!(keys[3], title_key("Temp task"));
        assert!(records[&keys[3]].get("departedAt").is_none());
        assert_eq!(records[&keys[3]]["status"], "pending");

        // Ambiguous 2-to-1 contiguous replacement must NOT guess which old task was renamed.
        let amb_prev = json!({
            "revision": 1,
            "tasks": [
                {"title": "Old1", "status": "in_progress"},
                {"title": "Old2", "status": "in_progress"}
            ]
        });
        let amb_next = json!({
            "revision": 2,
            "tasks": [{"title": "Combined", "status": "in_progress"}]
        });
        let amb_matched = plan_transition_match_existing(
            &amb_prev,
            &[title_key("Old1"), title_key("Old2")],
            &amb_next,
        );
        assert_eq!(amb_matched, vec![None]);

        // Duplicate identical titles get distinct keys (first gets title_key, second gets unique_key).
        let dup_board = json!({
            "revision": 1,
            "updatedAt": 100,
            "summary": "S",
            "tasks": [
                {"title": "Repeat", "status": "pending"},
                {"title": "Repeat", "status": "pending"}
            ]
        });
        let (_, dup_keys) = fold_boards(&scope, &[dup_board]).unwrap();
        let dup_keys = dup_keys.unwrap();
        assert_eq!(dup_keys[0], title_key("Repeat"));
        assert_eq!(dup_keys[1], unique_key("Repeat", 1, 1));
        assert_ne!(dup_keys[0], dup_keys[1]);
    }

    #[test]
    fn boards_from_rounds_translations_due_outcome_history_page_and_report_links() {
        // Replay update_task_progress + todo_write + reset on rev==1 + post-commit committed error.
        let rounds = vec![
            json!({
                "toolName": "update_task_progress",
                "tEnd": 100,
                "toolArgs": {"summary": "S1", "tasks": [{"title": "T1", "status": "pending"}]},
                "toolContent": {"changed": true, "revision": 1}
            }),
            json!({
                "toolName": "update_task_progress",
                "tEnd": 200,
                "toolArgs": {"changes": [{"title": "T1", "status": "in_progress"}]},
                "toolContent": {"code": "task_board_post_commit_failure", "details": {"committed": true}},
                "results": [{"coordinatorProgress": {"revision": 2}}]
            }),
            json!({
                "toolName": "todo_write",
                "tEnd": 300,
                "toolArgs": {"todos": [{"content": "T1", "status": "completed"}], "explanation": "done"},
                "results": [{"coordinatorProgress": {"revision": 3}}]
            }),
        ];
        let replayed = boards_from_rounds_candidates(&rounds);
        assert_eq!(replayed.len(), 3);
        assert_eq!(replayed[1]["tasks"][0]["status"], "in_progress");
        assert_eq!(replayed[2]["tasks"][0]["status"], "completed");

        // carry_translation merges stored + board translations and clears when target absent.
        let mut rec = json!({"title": "Build", "progress": "Half", "reason": "Wait"});
        assert_eq!(task_texts(&rec), vec!["Build", "Half", "Wait"]);
        carry_translation(
            &mut rec,
            Some(&json!({"target": "zh", "texts": [{"source": "Build", "text": "构建"}]})),
            Some(&json!({"target": "zh", "texts": [{"source": "Half", "text": "一半"}]})),
            Some("zh"),
        );
        assert_eq!(rec["translation"]["texts"].as_array().unwrap().len(), 2);

        // due_outcome covers met, missed, withdrawn, open.
        assert_eq!(
            due_outcome(&json!({"dueAt": 100, "status": "cancelled"}), 200),
            Some("withdrawn")
        );
        assert_eq!(
            due_outcome(
                &json!({"dueAt": 100, "status": "completed", "completedAt": 90}),
                200
            ),
            Some("met")
        );
        assert_eq!(
            due_outcome(
                &json!({"dueAt": 100, "status": "completed", "completedAt": 110}),
                200
            ),
            Some("missed")
        );
        assert_eq!(
            due_outcome(&json!({"dueAt": 100, "status": "pending"}), 50),
            Some("open")
        );
        assert_eq!(
            due_outcome(&json!({"dueAt": 100, "status": "pending"}), 150),
            Some("missed")
        );

        // build_history_entry, validate_history_query, and paginated build_history_page.
        let k1 = title_key("Alpha");
        let k2 = title_key("Beta");
        let e1 = build_history_entry(
            &json!({"key": k1, "title": "Alpha", "status": "in_progress", "changedAt": 200, "dueAt": 500}),
            Some(&json!({"updatedAt": 250})),
            Some(&json!({"title": "Alpha", "status": "in_progress", "progress": "working"})),
            300,
        )
        .unwrap();
        assert_eq!(e1["onBoard"], true);
        assert_eq!(e1["dropped"], false);
        assert_eq!(e1["dueOutcome"], "open");

        let e2 = build_history_entry(
            &json!({"key": k2, "title": "Beta", "formerTitles": ["Old Beta"], "status": "pending", "changedAt": 100}),
            None,
            None,
            300,
        )
        .unwrap();
        assert_eq!(e2["onBoard"], false);
        assert_eq!(e2["dropped"], true);

        let groups = vec!["in_progress".to_owned(), "dropped".to_owned()];
        assert_eq!(
            validate_history_query(&groups, Some("bogus"), &json!(""), &Value::Null),
            Err(crate::error::value(
                "group must be one of in_progress, dropped"
            ))
        );
        assert_eq!(
            validate_history_query(&groups, None, &json!(123), &Value::Null),
            Err(crate::error::value("q must be text"))
        );

        let page1 = build_history_page(
            &groups,
            1,
            "/repo",
            &json!("c1"),
            &json!(1),
            true,
            None,
            vec![e1.clone(), e2.clone()],
            None,
            "",
            None,
        );
        assert_eq!(page1["coverage"], "page");
        assert_eq!(page1["counts"], json!({"in_progress": 1, "dropped": 1}));
        let cur = page1["nextCursor"].as_str().unwrap();
        let validated = validate_history_query(&groups, None, &json!(""), &json!(cur)).unwrap();
        let after_arr = validated["after"].as_array().unwrap();
        let after_tuple = (
            after_arr[0].as_i64().unwrap(),
            after_arr[1].as_i64().unwrap(),
            after_arr[2].as_str().unwrap().to_owned(),
        );
        let page2 = build_history_page(
            &groups,
            1,
            "/repo",
            &json!("c1"),
            &json!(1),
            true,
            None,
            vec![e1.clone(), e2.clone()],
            None,
            "",
            Some(after_tuple),
        );
        assert_eq!(page2["coverage"], "complete");
        assert_eq!(page2["tasks"][0]["title"], "Beta");

        // Cursor for a different query needle is rejected.
        assert_eq!(
            validate_history_query(&groups, None, &json!("beta"), &json!(cur)),
            Err(crate::error::value(
                "cursor does not belong to this history query"
            ))
        );

        // report_links_prefix & resolve_report_tasks_pure matches current, former, case/ws-normalized, and reports missing.
        assert!(report_links_prefix(1, "/p", "c1").starts_with("1:"));
        let (found, missing) = resolve_report_tasks_pure(
            &[e1, e2],
            &[
                "alpha".to_owned(),
                "old  beta".to_owned(),
                "Nonexistent".to_owned(),
            ],
        );
        assert_eq!(found.len(), 2);
        assert_eq!(found[0]["title"], "Alpha");
        assert_eq!(found[1]["title"], "Beta");
        assert_eq!(missing, vec!["Nonexistent".to_owned()]);
    }
}
