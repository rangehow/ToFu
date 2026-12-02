//! Codex CLI freeform `apply_patch` payload -> `edit_file` conversion.

use indexmap::IndexSet;
use serde_json::{json, Value};

use crate::error::RpcResult;

const BEGIN: &str = "*** Begin Patch";
const END: &str = "*** End Patch";
const ADD: &str = "*** Add File:";
const DELETE: &str = "*** Delete File:";
const UPDATE: &str = "*** Update File:";
const MOVE: &str = "*** Move to:";
const EOF_MARK: &str = "*** End of File";
const LOOKAHEAD_CHARS: usize = 400;

pub fn looks_like_codex_patch(text: &str) -> bool {
    let prefix: String = text.chars().take(LOOKAHEAD_CHARS).collect();
    prefix.contains(BEGIN)
}

fn convert_hunk(path: &str, hunk: &[String]) -> Result<Option<Value>, String> {
    let old_lines: Vec<&str> = hunk
        .iter()
        .filter(|l| l.starts_with(' ') || l.starts_with('-'))
        .map(|l| &l[1..])
        .collect();
    let new_lines: Vec<&str> = hunk
        .iter()
        .filter(|l| l.starts_with(' ') || l.starts_with('+'))
        .map(|l| &l[1..])
        .collect();
    let old_block = old_lines.join("\n");
    let new_block = new_lines.join("\n");
    if old_block.trim().is_empty() && new_block.trim().is_empty() {
        return Ok(None);
    }
    if old_block.is_empty() {
        return Err(format!(
            "a hunk for `{path}` only adds lines without context lines \
             to anchor on; re-issue with edit_file: put an existing line \
             next to the addition in `anchor`, and that line plus the new \
             lines in `content`."
        ));
    }
    Ok(Some(json!({
        "path": path,
        "anchor": old_block,
        "content": new_block,
    })))
}

fn py_repr_str(s: &str) -> String {
    let escaped = s
        .replace('\\', "\\\\")
        .replace('\'', "\\'")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace('\t', "\\t");
    format!("'{escaped}'")
}

pub fn parse_codex_patch(text: &str) -> (Option<Value>, String) {
    let lines: Vec<&str> = text.lines().collect();
    let Some(start) = lines.iter().position(|line| line.trim() == BEGIN) else {
        return (None, format!("missing `{BEGIN}` marker"));
    };

    let mut edits: Vec<Value> = Vec::new();
    let mut paths: IndexSet<String> = IndexSet::new();
    let mut index = start + 1;
    let mut saw_end = false;

    while index < lines.len() {
        let stripped = lines[index].trim();
        if stripped.is_empty() {
            index += 1;
            continue;
        }
        if stripped == END {
            saw_end = true;
            break;
        }
        if let Some(rest) = stripped.strip_prefix(ADD) {
            return (
                None,
                format!(
                    "this harness edits existing files with edit_file; create \
                     `{}` with a separate write_file call instead of apply_patch Add File.",
                    rest.trim()
                ),
            );
        }
        if let Some(rest) = stripped.strip_prefix(DELETE) {
            return (
                None,
                format!(
                    "apply_patch Delete File is not supported here; to empty \
                     `{}`, use edit_file with the text as `anchor` and empty `content`.",
                    rest.trim()
                ),
            );
        }
        if let Some(rest) = stripped.strip_prefix(UPDATE) {
            let path = rest.trim();
            if path.is_empty() {
                return (None, "Update File requires a path".to_owned());
            }
            index += 1;
            if index < lines.len() && lines[index].trim().starts_with(MOVE) {
                return (
                    None,
                    "apply_patch Move to (rename) is not supported by edit_file; \
                     apply the content edits without renaming, then ask before moving the file."
                        .to_owned(),
                );
            }
            let mut hunk: Vec<String> = Vec::new();
            while index < lines.len() {
                let body = lines[index];
                let body_stripped = body.trim();
                if body.starts_with("***") {
                    if body_stripped == EOF_MARK {
                        index += 1;
                    }
                    break;
                }
                if body_stripped.starts_with("@@") {
                    match convert_hunk(path, &hunk) {
                        Err(e) => return (None, e),
                        Ok(Some(edit)) => {
                            edits.push(edit);
                            paths.insert(path.to_owned());
                        }
                        Ok(None) => {}
                    }
                    hunk.clear();
                    index += 1;
                    continue;
                }
                if body.starts_with(' ') || body.starts_with('-') || body.starts_with('+') {
                    hunk.push(body.to_owned());
                } else {
                    hunk.push(format!(" {body}"));
                }
                index += 1;
            }
            match convert_hunk(path, &hunk) {
                Err(e) => return (None, e),
                Ok(Some(edit)) => {
                    edits.push(edit);
                    paths.insert(path.to_owned());
                }
                Ok(None) => {}
            }
            continue;
        }
        let preview: String = stripped.chars().take(80).collect();
        return (
            None,
            format!("unrecognized patch line: {}", py_repr_str(&preview)),
        );
    }

    if !saw_end && edits.is_empty() {
        return (
            None,
            format!("missing `{END}` and no complete file operation found"),
        );
    }
    if edits.is_empty() {
        return (None, "no convertible Update File hunks found".to_owned());
    }
    let description = if paths.len() == 1 {
        format!("Update {}", paths[0])
    } else {
        format!("Update {} files via patch", paths.len())
    };
    let description_capped: String = description.chars().take(120).collect();
    (
        Some(json!({
            "description": description_capped,
            "edits": edits,
        })),
        String::new(),
    )
}

pub fn op_looks_like_codex_patch(payload: &Value) -> RpcResult<Value> {
    let ok = payload
        .get("text")
        .and_then(Value::as_str)
        .map(looks_like_codex_patch)
        .unwrap_or(false);
    Ok(Value::Bool(ok))
}

pub fn op_parse_codex_patch(payload: &Value) -> RpcResult<Value> {
    let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
    let (args, err) = parse_codex_patch(text);
    Ok(json!([args, err]))
}
