//! Tool-name alias resolution and hallucinated-tool classification.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Value};

use crate::error::RpcResult;

const SQUASH_MIN_LEN: usize = 4;

fn static_tool_alias(lower: &str) -> Option<&'static str> {
    match lower {
        "grep_search" => Some("search_files"),
        // file reading
        "read_file" | "read" | "read_text" | "read_text_file" | "readfile" | "cat"
        | "open_file" | "view_file" | "view" | "read_many_files" => Some("read_files"),
        // directory listing
        "ls" | "list_directory" | "list_files" | "listdir" | "dir" => Some("list_dir"),
        // content search
        "grep" | "grep_file" | "search" | "search_text" | "ripgrep" | "rg" => Some("search_files"),
        // filename search
        "find" | "find_file" | "glob" => Some("find_files"),
        // writing
        "write" | "writefile" | "write_files" | "create_file" | "save_file" => Some("write_file"),
        // editing
        "edit" | "edit_file" | "str_replace" | "str_replace_editor" | "search_replace"
        | "replace" | "strreplacefile" => Some("apply_diff"),
        "edits" | "multiedit" => Some("apply_diffs"),
        // shell
        "bash" | "shell" | "sh" | "exec" | "execute" | "execute_command" | "terminal"
        | "command" | "run_shell_command" | "exec_command" | "execute_bash" => Some("run_command"),
        // unified async handles
        "check_background_command" | "await_agents" | "await_task" | "await_project_workers" => {
            Some("poll")
        }
        "kill_background_command" => Some("kill"),
        // fetch / search
        "fetch" | "fetch_page" | "webfetch" | "browse" | "open_url" | "fetchurl" | "web_fetch" => {
            Some("fetch_url")
        }
        "websearch" | "google" | "google_web_search" | "searchweb" => Some("web_search"),
        "download_url_to_server" => Some("browser_download_url_to_server"),
        // large tool-result continuation
        "read_artifact" => Some("read_tool_artifact"),
        // images
        "view_image" => Some("inspect_image"),
        // checklists
        "todo_list" | "settodolist" | "todowrite" | "write_todos" | "update_plan" => {
            Some("todo_write")
        }
        // ask the user
        "askuserquestion" | "ask_user" | "ask_user_question" | "ask" | "question" => {
            Some("ask_human")
        }
        // skills
        "skill" => Some("load_skill"),
        // subagents
        "task" | "agent" => Some("spawn_agents"),
        _ => None,
    }
}

fn is_edit_file_convergence_alias(lower: &str) -> bool {
    matches!(
        lower,
        "apply_diff"
            | "apply_diffs"
            | "insert_content"
            | "insert_contents"
            | "edit"
            | "str_replace"
            | "str_replace_editor"
            | "search_replace"
            | "replace"
            | "edits"
            | "multiedit"
            | "insert"
            | "strreplacefile"
            | "apply_patch"
    )
}

pub fn resolve_tool_name(name: &str, valid: &HashSet<String>) -> (String, Option<&'static str>) {
    if name.is_empty() {
        return (String::new(), None);
    }
    if valid.contains(name) {
        return (name.to_owned(), None);
    }
    let low = name.to_lowercase();
    if valid.contains("edit_file") && is_edit_file_convergence_alias(&low) {
        return ("edit_file".to_owned(), Some("alias"));
    }
    if let Some(target) = static_tool_alias(&low) {
        if valid.contains(target) {
            return (target.to_owned(), Some("alias"));
        }
    }
    let ci_matches: Vec<&String> = valid.iter().filter(|t| t.to_lowercase() == low).collect();
    if ci_matches.len() == 1 {
        return (ci_matches[0].clone(), Some("casefold"));
    }
    (name.to_owned(), None)
}

/// Exact Python `difflib.SequenceMatcher(None, a, b).ratio()` port (Ratcliff/Obershelp).
fn difflib_ratio(a: &str, b: &str) -> f64 {
    let a_chars: Vec<char> = a.chars().collect();
    let b_chars: Vec<char> = b.chars().collect();
    let n = a_chars.len();
    let m = b_chars.len();
    if n == 0 && m == 0 {
        return 1.0;
    }
    let mut b2j: HashMap<char, Vec<usize>> = HashMap::new();
    for (i, &ch) in b_chars.iter().enumerate() {
        b2j.entry(ch).or_default().push(i);
    }

    let find_longest_match =
        |alo: usize, ahi: usize, blo: usize, bhi: usize| -> (usize, usize, usize) {
            let mut besti = alo;
            let mut bestj = blo;
            let mut bestsize = 0usize;
            let mut j2len: HashMap<usize, usize> = HashMap::new();
            for (i, ch) in a_chars.iter().enumerate().take(ahi).skip(alo) {
                let mut newj2len: HashMap<usize, usize> = HashMap::new();
                if let Some(positions) = b2j.get(ch) {
                    for &j in positions {
                        if j < blo {
                            continue;
                        }
                        if j >= bhi {
                            break;
                        }
                        let k = j2len.get(&j.wrapping_sub(1)).copied().unwrap_or(0) + 1;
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
            (besti, bestj, bestsize)
        };

    let mut queue: Vec<(usize, usize, usize, usize)> = vec![(0, n, 0, m)];
    let mut matched = 0usize;
    while let Some((alo, ahi, blo, bhi)) = queue.pop() {
        let (i, j, k) = find_longest_match(alo, ahi, blo, bhi);
        if k > 0 {
            matched += k;
            if alo < i && blo < j {
                queue.push((alo, i, blo, j));
            }
            if i + k < ahi && j + k < bhi {
                queue.push((i + k, ahi, j + k, bhi));
            }
        }
    }
    (2.0 * matched as f64) / ((n + m) as f64)
}

fn squash_with_starts(name: &str) -> (String, HashSet<usize>) {
    let mut out = String::new();
    let mut starts = HashSet::new();
    let mut at_boundary = true;
    let mut char_pos = 0usize;
    for ch in name.chars() {
        if ch.is_alphanumeric() {
            if at_boundary {
                starts.insert(char_pos);
            }
            out.push(ch);
            char_pos += 1;
            at_boundary = false;
        } else {
            at_boundary = true;
        }
    }
    (out, starts)
}

fn squashed_segment_match(a: &str, b: &str) -> f64 {
    let (a_sq, a_starts) = squash_with_starts(a);
    let (b_sq, b_starts) = squash_with_starts(b);
    for (containing, contained, starts) in [(&a_sq, &b_sq, &a_starts), (&b_sq, &a_sq, &b_starts)] {
        let c_len = contained.chars().count();
        let h_len = containing.chars().count();
        if c_len < SQUASH_MIN_LEN || c_len >= h_len {
            continue;
        }
        let mut search_byte = 0usize;
        while let Some(rel) = containing[search_byte..].find(contained.as_str()) {
            let abs_byte = search_byte + rel;
            let char_idx = containing[..abs_byte].chars().count();
            if starts.contains(&char_idx) {
                return 0.85;
            }
            if let Some(ch) = containing[abs_byte..].chars().next() {
                search_byte = abs_byte + ch.len_utf8();
            } else {
                break;
            }
        }
    }
    0.0
}

fn alnum_tokens(s: &str) -> HashSet<String> {
    let mut out = HashSet::new();
    let mut cur = String::new();
    for ch in s.chars() {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
            cur.push(ch);
        } else if !cur.is_empty() {
            out.insert(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        out.insert(cur);
    }
    out
}

pub fn name_similarity(a: &str, b: &str) -> f64 {
    let a_l = a.to_lowercase();
    let b_l = b.to_lowercase();
    if a_l.is_empty() || b_l.is_empty() {
        return 0.0;
    }
    let mut ratio = difflib_ratio(&a_l, &b_l);
    let a_tok = alnum_tokens(&a_l);
    let b_tok = alnum_tokens(&b_l);
    if !a_tok.is_empty() && !b_tok.is_empty() {
        let inter = a_tok.intersection(&b_tok).count();
        let union = a_tok.union(&b_tok).count();
        let overlap = inter as f64 / union as f64;
        ratio = ratio.max(0.5 * ratio + 0.5 * overlap);
    }
    if b_l.contains(&a_l) || a_l.contains(&b_l) {
        ratio = ratio.max(0.85);
    }
    ratio = ratio.max(squashed_segment_match(&a_l, &b_l));
    ratio
}

pub fn suggest_tool_names(
    name: &str,
    known: &[String],
    limit: usize,
    threshold: f64,
) -> Vec<String> {
    if name.is_empty() || known.is_empty() {
        return Vec::new();
    }
    let mut scored: Vec<(&String, f64)> = known
        .iter()
        .map(|t| (t, name_similarity(name, t)))
        .collect();
    scored.sort_by(|a, b| b.1.total_cmp(&a.1));
    scored
        .into_iter()
        .take(limit)
        .filter(|(_, s)| *s >= threshold)
        .map(|(t, _)| t.clone())
        .collect()
}

pub fn op_resolve_tool_name(payload: &Value) -> RpcResult<Value> {
    let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
    let known: HashSet<String> = payload
        .get("known")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let (resolved, kind) = resolve_tool_name(name, &known);
    Ok(json!([resolved, kind]))
}

pub fn op_name_similarity(payload: &Value) -> RpcResult<Value> {
    let a = payload.get("a").and_then(Value::as_str).unwrap_or("");
    let b = payload.get("b").and_then(Value::as_str).unwrap_or("");
    Ok(json!(name_similarity(a, b)))
}

pub fn op_suggest_tool_names(payload: &Value) -> RpcResult<Value> {
    let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
    let known: Vec<String> = payload
        .get("known")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let limit = payload.get("limit").and_then(Value::as_u64).unwrap_or(3) as usize;
    let threshold = payload
        .get("threshold")
        .and_then(Value::as_f64)
        .unwrap_or(0.45);
    Ok(json!(suggest_tool_names(name, &known, limit, threshold)))
}

pub fn op_classify_tool_call(payload: &Value) -> RpcResult<Value> {
    let Some(name) = payload.get("name").and_then(Value::as_str) else {
        let attempted = payload
            .get("name_repr")
            .and_then(Value::as_str)
            .unwrap_or("");
        return Ok(json!({
            "kind": "hallucinated",
            "attempted": attempted,
            "suggestions": [],
        }));
    };
    if name.is_empty() {
        return Ok(json!({
            "kind": "hallucinated",
            "attempted": "",
            "suggestions": [],
        }));
    }
    let known: Vec<String> = payload
        .get("known")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    if known.iter().any(|k| k == name) {
        return Ok(Value::Null);
    }
    let suggestions = suggest_tool_names(name, &known, 3, 0.45);
    Ok(json!({
        "kind": "hallucinated",
        "attempted": name,
        "suggestions": suggestions,
    }))
}
