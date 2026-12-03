//! Ranked repository map formatter matching `lib/repo_map/render.py`.

use serde_json::{json, Value};
use std::collections::HashSet;
use std::fmt::Write as _;

use crate::error::{CoreUtilsError, CoreUtilsResult};
use crate::repo_map::wire::PyStr;

const CHARS_PER_TOKEN: usize = 3;

struct TagEntry {
    name: String,
    line: i64,
    signature: String,
    indent: usize,
}

pub fn op_render_map(payload: &Value) -> CoreUtilsResult<Value> {
    let file_scores = payload
        .get("file_scores")
        .and_then(Value::as_object)
        .ok_or_else(|| CoreUtilsError::value_error("file_scores must be an object"))?;
    let tags_by_file = payload
        .get("tags_by_file")
        .and_then(Value::as_object)
        .ok_or_else(|| CoreUtilsError::value_error("tags_by_file must be an object"))?;
    let chat: HashSet<PyStr> = payload
        .get("chat_rel_paths")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .filter_map(|s| PyStr::from_wire(s).ok())
                .collect()
        })
        .unwrap_or_default();

    let mut scored: Vec<(f64, PyStr, Vec<TagEntry>)> = Vec::new();
    for (path_wire, score_val) in file_scores {
        let Some(score) = score_val.as_f64() else {
            continue;
        };
        let Some(tag_arr) = tags_by_file.get(path_wire).and_then(Value::as_array) else {
            continue;
        };
        if tag_arr.is_empty() {
            continue;
        }
        let path = PyStr::from_wire(path_wire)?;
        let boosted = score + if chat.contains(&path) { 1e-9 } else { 0.0 };
        let mut entries = Vec::with_capacity(tag_arr.len());
        for t in tag_arr {
            let Some(obj) = t.as_object() else {
                continue;
            };
            entries.push(TagEntry {
                name: obj
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                line: obj.get("line").and_then(Value::as_i64).unwrap_or(0),
                signature: obj
                    .get("signature")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                indent: obj.get("indent").and_then(Value::as_u64).unwrap_or(0) as usize,
            });
        }
        scored.push((boosted, path, entries));
    }

    // Sort by (-boosted_score, python_codepoint_order(path)).
    scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

    let mut blocks: Vec<String> = Vec::with_capacity(scored.len());
    let mut tags_shown = 0usize;
    for (_score, path, tags) in &scored {
        let mut block = String::new();
        let display = path.render_display_path();
        let _ = write!(block, "{display}:");
        for tag in tags {
            block.push('\n');
            for _ in 0..=tag.indent {
                block.push_str("  ");
            }
            let body = if tag.signature.is_empty() {
                tag.name.as_str()
            } else {
                tag.signature.as_str()
            };
            let _ = write!(block, "{}: {body}", tag.line);
            tags_shown += 1;
        }
        blocks.push(block);
    }

    let text = if blocks.is_empty() {
        String::new()
    } else {
        let mut joined = blocks.join("\n\n");
        joined.push('\n');
        joined
    };

    let files_count = scored.len();
    let est_tokens = text.chars().count().div_ceil(CHARS_PER_TOKEN);

    Ok(json!({
        "text": text,
        "stats": {
            "files_total": files_count,
            "files_shown": files_count,
            "tags_shown": tags_shown,
            "est_tokens": est_tokens,
            "omitted": 0,
        },
    }))
}
