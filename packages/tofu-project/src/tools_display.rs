//! Pure-Rust project tool display & one-line args brief formatting
//! (`packages/tofu-project/src`).

use serde_json::Value;
use std::collections::{BTreeMap, HashMap};

use crate::read_tools_core::normalize_line_range;

const PROJECT_DISPLAY_TOOLS: &[&str] = &[
    "read_files",
    "search_files",
    "grep_search",
    "list_dir",
    "find_files",
    "create_project",
    "write_file",
    "edit_file",
    "apply_diff",
    "apply_diffs",
    "insert_content",
    "insert_contents",
    "run_command",
];

fn search_scope_label(spec: &Value) -> String {
    let inc = spec.get("include").and_then(Value::as_str).unwrap_or("");
    let search_path = spec.get("path").and_then(Value::as_str).unwrap_or("");
    if !inc.is_empty() && !search_path.is_empty() {
        format!(" in {inc} ({search_path})")
    } else if !inc.is_empty() {
        format!(" in {inc}")
    } else if !search_path.is_empty() {
        format!(" in {search_path}")
    } else {
        String::new()
    }
}

fn find_label(spec: &Value) -> String {
    let search_path = spec.get("path").and_then(Value::as_str).unwrap_or("");
    let pat = spec.get("pattern").and_then(Value::as_str).unwrap_or("?");
    if search_path.is_empty() {
        pat.to_owned()
    } else {
        format!("{pat} in {search_path}")
    }
}

fn split_rootname(path_str: &str) -> (&str, &str) {
    let Some((head, rest)) = path_str.split_once(':') else {
        return ("", path_str);
    };
    if head.is_empty() || head.contains('/') || head.contains('\\') {
        return ("", path_str);
    }
    if head.chars().count() == 1 && head.chars().next().is_some_and(|c| c.is_alphabetic()) {
        return ("", path_str);
    }
    (&path_str[..head.len() + 1], rest)
}

fn take_chars(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

pub fn project_tool_display(
    fn_name: &str,
    fn_args: &Value,
    attachment_names: &BTreeMap<String, String>,
) -> String {
    let Some(obj) = fn_args.as_object() else {
        return format!("{fn_name}({fn_args})");
    };
    match fn_name {
        "read_files" => {
            let parsed_reads: Option<Value> = match obj.get("reads") {
                Some(Value::String(s)) => serde_json::from_str::<Value>(s).ok(),
                Some(other) => Some(other.clone()),
                None => None,
            };
            let reads_arr: Option<Vec<Value>> = match parsed_reads {
                Some(Value::Array(a)) if !a.is_empty() => Some(a),
                None if obj.contains_key("path") => Some(vec![fn_args.clone()]),
                _ => None,
            };
            let Some(reads) = reads_arr else {
                return "Read files (empty)".to_owned();
            };
            let mut order: Vec<String> = Vec::new();
            let mut grouped: HashMap<String, Vec<String>> = HashMap::new();
            for r in reads {
                if let Some(s) = r.as_str() {
                    if !grouped.contains_key(s) {
                        order.push(s.to_owned());
                        grouped.insert(s.to_owned(), Vec::new());
                    }
                    continue;
                }
                let Some(robj) = r.as_object() else {
                    continue;
                };
                let p = robj
                    .get("path")
                    .and_then(Value::as_str)
                    .unwrap_or("?")
                    .to_owned();
                let sl = robj.get("start_line").and_then(Value::as_i64);
                let el = robj.get("end_line").and_then(Value::as_i64);
                let (sl, el, _) = normalize_line_range(sl, el);
                if !grouped.contains_key(&p) {
                    order.push(p.clone());
                    grouped.insert(p.clone(), Vec::new());
                }
                let entry = grouped.get_mut(&p).expect("inserted");
                if let (Some(s), Some(e)) = (sl, el) {
                    entry.push(format!("L{s}-{e}"));
                } else if let Some(s) = sl {
                    entry.push(format!("L{s}+"));
                }
            }
            let n_files = order.len();
            let mut base_counts: HashMap<String, usize> = HashMap::new();
            for p in &order {
                let (_, bare) = split_rootname(p);
                let base = bare.rsplit('/').next().unwrap_or(bare);
                *base_counts.entry(base.to_owned()).or_insert(0) += 1;
            }
            let mut parts: Vec<String> = Vec::new();
            for p in order.iter().take(4) {
                let display_name = if p.starts_with("att_media_") || p.starts_with("att_txt_") {
                    if let Some(exact) = attachment_names.get(p) {
                        format!("uploaded attachment \"{exact}\"")
                    } else {
                        format!("uploaded attachment {p}")
                    }
                } else {
                    let (prefix, bare) = split_rootname(p);
                    let base = bare.rsplit('/').next().unwrap_or(bare);
                    let is_dup = base_counts.get(base).copied().unwrap_or(0) > 1;
                    let name = if is_dup {
                        let segs: Vec<&str> = bare.rsplitn(3, '/').collect();
                        if segs.len() >= 2 {
                            format!("{}/{}", segs[1], segs[0])
                        } else {
                            base.to_owned()
                        }
                    } else {
                        base.to_owned()
                    };
                    format!("{prefix}{name}")
                };
                let ranges = &grouped[p];
                if !ranges.is_empty() {
                    parts.push(format!("{display_name} {}", ranges.join(", ")));
                } else {
                    parts.push(display_name);
                }
            }
            let suffix = if n_files > 4 {
                format!(" +{} more", n_files - 4)
            } else {
                String::new()
            };
            let plural = if n_files != 1 { "s" } else { "" };
            format!("Read {n_files} file{plural}: {}{suffix}", parts.join("; "))
        }
        "search_files" | "grep_search" => {
            if let Some(searches) = obj
                .get("searches")
                .and_then(Value::as_array)
                .filter(|a| !a.is_empty())
            {
                let n = searches.len();
                let entries: Vec<String> = searches
                    .iter()
                    .take(4)
                    .filter(|s| s.is_object())
                    .map(|s| {
                        let pat = s.get("pattern").and_then(Value::as_str).unwrap_or("?");
                        format!("/{}/{}", take_chars(pat, 30), search_scope_label(s))
                    })
                    .collect();
                let suffix = if n > 4 {
                    format!(" +{} more", n - 4)
                } else {
                    String::new()
                };
                return format!("Search {n} patterns: {}{suffix}", entries.join("; "));
            }
            let pat = obj.get("pattern").and_then(Value::as_str).unwrap_or("?");
            format!(
                "Search /{}/{}",
                take_chars(pat, 40),
                search_scope_label(fn_args)
            )
        }
        "list_dir" => {
            let p = obj.get("path").and_then(Value::as_str).unwrap_or(".");
            format!("List {p}")
        }
        "find_files" => {
            if let Some(searches) = obj
                .get("searches")
                .and_then(Value::as_array)
                .filter(|a| !a.is_empty())
            {
                let n = searches.len();
                let entries: Vec<String> = searches
                    .iter()
                    .take(4)
                    .filter(|s| s.is_object())
                    .map(find_label)
                    .collect();
                let suffix = if n > 4 {
                    format!(" +{} more", n - 4)
                } else {
                    String::new()
                };
                return format!("Find {n} patterns: {}{suffix}", entries.join("; "));
            }
            format!("Find {}", find_label(fn_args))
        }
        "create_project" => {
            let p = obj.get("path").and_then(Value::as_str).unwrap_or("?");
            let nm = obj.get("name").and_then(Value::as_str).unwrap_or("");
            if nm.is_empty() {
                format!("Create project {p}")
            } else {
                format!("Create project {p} (name={nm})")
            }
        }
        "write_file" => {
            let p = obj.get("path").and_then(Value::as_str).unwrap_or("?");
            let desc = obj.get("description").and_then(Value::as_str).unwrap_or("");
            if desc.is_empty() {
                format!("Write {p}")
            } else {
                format!("Write {p} \u{2014} {desc}")
            }
        }
        "edit_file" => {
            if let Some(edits) = obj
                .get("edits")
                .and_then(Value::as_array)
                .filter(|a| !a.is_empty())
            {
                let batch_path = obj.get("path").and_then(Value::as_str);
                let mut paths: Vec<String> = Vec::new();
                for e in edits {
                    let Some(eo) = e.as_object() else { continue };
                    let p = eo
                        .get("path")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .or(batch_path.filter(|s| !s.is_empty()))
                        .unwrap_or("?");
                    if !paths.iter().any(|x| x == p) {
                        paths.push(p.to_owned());
                    }
                }
                let desc = obj
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                let label = if paths.len() == 1 {
                    format!("Edit {}", paths[0])
                } else {
                    format!("Edit {} files", paths.len())
                };
                return if desc.is_empty() {
                    label
                } else {
                    format!("{label} \u{2014} {desc}")
                };
            }
            "Edit (empty)".to_owned()
        }
        "apply_diff" => {
            let p = obj.get("path").and_then(Value::as_str).unwrap_or("?");
            let desc = obj.get("description").and_then(Value::as_str).unwrap_or("");
            if desc.is_empty() {
                format!("Patch {p}")
            } else {
                format!("Patch {p} \u{2014} {desc}")
            }
        }
        "apply_diffs" => {
            if let Some(edits) = obj
                .get("edits")
                .and_then(Value::as_array)
                .filter(|a| !a.is_empty())
            {
                let mut paths: Vec<String> = Vec::new();
                for e in edits {
                    let Some(eo) = e.as_object() else { continue };
                    let p = eo.get("path").and_then(Value::as_str).unwrap_or("?");
                    if !paths.iter().any(|x| x == p) {
                        paths.push(p.to_owned());
                    }
                }
                let desc = obj.get("description").and_then(Value::as_str).unwrap_or("");
                let label = if paths.len() == 1 {
                    format!("Patch {}", paths[0])
                } else if paths.len() <= 3 {
                    format!("Patch {}", paths.join(", "))
                } else {
                    format!("Patch {} files", paths.len())
                };
                return if desc.is_empty() {
                    label
                } else {
                    format!("{label} \u{2014} {desc}")
                };
            }
            "Patch (empty)".to_owned()
        }
        "insert_content" => {
            let p = obj.get("path").and_then(Value::as_str).unwrap_or("?");
            let desc = obj.get("description").and_then(Value::as_str).unwrap_or("");
            let pos = obj
                .get("position")
                .and_then(Value::as_str)
                .unwrap_or("after");
            if desc.is_empty() {
                format!("Insert into {p} ({pos})")
            } else {
                format!("Insert into {p} ({pos}) \u{2014} {desc}")
            }
        }
        "insert_contents" => {
            if let Some(edits) = obj
                .get("edits")
                .and_then(Value::as_array)
                .filter(|a| !a.is_empty())
            {
                let mut paths: Vec<String> = Vec::new();
                for e in edits {
                    let Some(eo) = e.as_object() else { continue };
                    let p = eo.get("path").and_then(Value::as_str).unwrap_or("?");
                    if !paths.iter().any(|x| x == p) {
                        paths.push(p.to_owned());
                    }
                }
                let desc = obj.get("description").and_then(Value::as_str).unwrap_or("");
                let label = if paths.len() == 1 {
                    format!("Insert into {}", paths[0])
                } else if paths.len() <= 3 {
                    format!("Insert into {}", paths.join(", "))
                } else {
                    format!("Insert into {} files", paths.len())
                };
                return if desc.is_empty() {
                    label
                } else {
                    format!("{label} \u{2014} {desc}")
                };
            }
            "Insert (empty)".to_owned()
        }
        "run_command" => obj
            .get("command")
            .and_then(Value::as_str)
            .unwrap_or("?")
            .to_owned(),
        _ => fn_name.to_owned(),
    }
}

pub fn clip_brief(text: &str, max_len: usize) -> String {
    if text.chars().count() > max_len {
        let keep = max_len.saturating_sub(1);
        let prefix: String = text.chars().take(keep).collect();
        format!("{prefix}\u{2026}")
    } else {
        text.to_owned()
    }
}

fn batch_terms_brief(items: &[Value], key: &str, singular_header: &str) -> String {
    let parts: Vec<String> = items
        .iter()
        .map(|it| {
            if let Some(o) = it.as_object() {
                match o.get(key) {
                    Some(Value::String(s)) if !s.is_empty() => s.clone(),
                    Some(v) if !v.is_null() => v.to_string(),
                    _ => "?".to_owned(),
                }
            } else if let Some(s) = it.as_str() {
                s.to_owned()
            } else {
                it.to_string()
            }
        })
        .collect();
    if parts.len() == 1 {
        parts[0].clone()
    } else {
        format!("{} {singular_header}: {}", parts.len(), parts.join("; "))
    }
}

pub fn format_tool_args_brief(
    fn_name: &str,
    fn_args: &Value,
    max_len: usize,
    attachment_names: &BTreeMap<String, String>,
) -> Option<String> {
    let parsed_val: Value;
    let effective = if let Some(s) = fn_args.as_str() {
        match serde_json::from_str::<Value>(s) {
            Ok(v) if v.is_object() => {
                parsed_val = v;
                &parsed_val
            }
            _ => return Some(clip_brief(s, max_len)),
        }
    } else {
        fn_args
    };
    let obj = effective.as_object()?;
    if PROJECT_DISPLAY_TOOLS.contains(&fn_name) {
        return Some(clip_brief(
            &project_tool_display(fn_name, effective, attachment_names),
            max_len,
        ));
    }
    if fn_name == "web_search" {
        if let Some(queries) = obj
            .get("queries")
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty())
        {
            return Some(clip_brief(
                &batch_terms_brief(queries, "query", "searches"),
                max_len,
            ));
        }
        let q = obj
            .get("query")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("web_search");
        return Some(clip_brief(q, max_len));
    }
    if fn_name == "fetch_url" {
        if let Some(urls) = obj
            .get("urls")
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty())
        {
            return Some(clip_brief(&batch_terms_brief(urls, "url", "URLs"), max_len));
        }
        let u = obj
            .get("url")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("fetch_url");
        return Some(clip_brief(u, max_len));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn display_formatting() {
        let empty = BTreeMap::new();
        assert_eq!(
            project_tool_display(
                "read_files",
                &json!({"reads": [{"path": "a/foo.py", "start_line": 10, "end_line": 5}, {"path": "b/foo.py"}]}),
                &empty,
            ),
            "Read 2 files: a/foo.py L5-10; b/foo.py"
        );
        assert_eq!(
            project_tool_display(
                "edit_file",
                &json!({"path": "x.py", "description": "fix bug", "edits": [{"anchor": "a", "content": "b"}]}),
                &empty,
            ),
            "Edit x.py \u{2014} fix bug"
        );
    }
}
