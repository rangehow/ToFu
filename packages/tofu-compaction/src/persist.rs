//! Layer-0 persistence formatting, filename helpers & format-aware splitters (`_persist/*`).

use std::collections::HashMap;
use std::path::Path;
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::common::{char_len, char_prefix, char_suffix, format_commas, human_size};

pub const PERSIST_PREVIEW_CHARS: usize = 2000;
const SEP: &str = "════════════════════";

fn vert_block_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?ms)(?:^=== Search:[^\n]*\n)?^═══ Vertical Search.*?^═══ Web Search Results ═══[^\n]*\n?")
            .expect("valid regex")
    })
}

fn decorative_line_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[\s═─—\-=_*#·•]+$").expect("valid regex"))
}

fn prefix_id_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(?:toolu_|call_|fc_)").expect("valid regex"))
}

fn result_num_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?m)^\[\d+\]").expect("valid regex"))
}

fn result_one_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?m)^\[1\]").expect("valid regex"))
}

fn title_line_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\[(\d+)\]\s*(.+)").expect("valid regex"))
}

fn grep_colon_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^([^:]+?):(\d+)[:：](.*)$").expect("valid regex"))
}

fn grep_dash_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^([^-]+?)-(\d+)-(.*)$").expect("valid regex"))
}

fn grep_match_count_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[^:]+?:\d+:").expect("valid regex"))
}

fn find_header_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"(?m)^Files matching "([^"]+)"(?: in ([^()]+?))? \((\d+) found\):"#)
            .expect("valid regex")
    })
}

fn fetch_header_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?m)^(?:Content from (\S+) \(([\d,]+) chars\):|Failed to fetch (\S+?)\.)")
            .expect("valid regex")
    })
}

pub fn short_id(tool_use_id: &str) -> String {
    let base = if tool_use_id.is_empty() {
        let hex = Uuid::new_v4().simple().to_string();
        hex[..12].to_owned()
    } else {
        tool_use_id.to_owned()
    };
    let replaced = base.replace('/', "_");
    let stripped = prefix_id_re().replace(&replaced, "");
    let tail = char_suffix(&stripped, 16);
    if tail.is_empty() {
        "id".to_owned()
    } else {
        tail.to_owned()
    }
}

pub fn first_meaningful_line(content: &str) -> String {
    let mut first = String::new();
    for line in content.trim_start().split('\n') {
        let stripped = line.trim();
        if stripped.is_empty() {
            continue;
        }
        if first.is_empty() {
            first = stripped.to_owned();
        }
        if !decorative_line_re().is_match(stripped) {
            return stripped.to_owned();
        }
    }
    first
}

pub fn sanitize_filename(s: &str, max_len: usize) -> String {
    let mut replaced = String::with_capacity(s.len());
    for ch in s.chars() {
        if ch.is_alphanumeric() || ch == '_' || ch == '-' {
            replaced.push(ch);
        } else {
            replaced.push('_');
        }
    }
    let mut collapsed = String::with_capacity(replaced.len());
    let mut prev_us = false;
    for ch in replaced.chars() {
        if ch == '_' {
            if !prev_us {
                collapsed.push('_');
            }
            prev_us = true;
        } else {
            collapsed.push(ch);
            prev_us = false;
        }
    }
    let trimmed = collapsed.trim_matches('_');
    if trimmed.is_empty() {
        "item".to_owned()
    } else {
        char_prefix(trimmed, max_len).to_owned()
    }
}

pub fn truncate_head_tail(content: &str, max_chars: usize) -> String {
    let original_len = char_len(content);
    let head_budget = ((max_chars as f64) * 0.70) as usize;
    let tail_budget = ((max_chars as f64) * 0.25) as usize;
    let head = char_prefix(content, head_budget);
    let tail = char_suffix(content, tail_budget);
    let truncated_count = original_len as i64 - head_budget as i64 - tail_budget as i64;
    let note = format!(
        "\n\n... [{} chars truncated — result was {} chars, budget is {}] ...\n\n",
        format_commas(truncated_count),
        format_commas(original_len as i64),
        format_commas(max_chars as i64),
    );
    format!("{head}{note}{tail}")
}

fn join_path(dir: &str, filename: &str) -> String {
    Path::new(dir).join(filename).to_string_lossy().into_owned()
}

/// Plan `web_search` split: returns `{headerLines: [...], items: [{filepath, body, tool, label, authority, indexHead, indexTail, previewLine, indexLines}]}` or `null`.
pub fn plan_web_search_split(
    content: &str,
    persist_dir: &str,
    safe_id: &str,
    relocate_vert: bool,
) -> Option<Value> {
    let mut vert_blocks: Vec<String> = if relocate_vert {
        vert_block_re()
            .find_iter(content)
            .map(|m| m.as_str().to_owned())
            .collect()
    } else {
        Vec::new()
    };
    let owned_content: String;
    let working: &str = if !vert_blocks.is_empty() {
        if vert_blocks
            .iter()
            .any(|b| b.contains(SEP) || result_num_re().is_match(b))
        {
            vert_blocks.clear();
            content
        } else {
            let stripped = vert_block_re().replace_all(content, "").into_owned();
            if result_one_re().is_match(&stripped) {
                owned_content = stripped;
                &owned_content
            } else {
                vert_blocks.clear();
                content
            }
        }
    } else {
        content
    };

    if !result_one_re().is_match(working) {
        return None;
    }
    let parts: Vec<&str> = working.split(SEP).collect();
    if parts.len() < 2 {
        return None;
    }

    let mut header_lines: Vec<String> = Vec::new();
    for vb in &vert_blocks {
        let trimmed = vb.trim();
        if !trimmed.is_empty() {
            header_lines.push(format!("{trimmed}\n"));
        }
    }
    header_lines.push(format!(
        "Search returned {} results, saved to separate files (total {}). The index below lists every result with a preview.\n\
IMPORTANT: do NOT stop after reading just one or two. Scan the whole index, pick EVERY result relevant to the task, and read them TOGETHER in a single read_files call (pass all the file paths in one `reads` array — batched reads are far cheaper than one-at-a-time). A broad search is wasted if you only open the top hit.\n",
        parts.len(),
        human_size(char_len(working) as i64)
    ));

    const SNIPPET_CHARS: usize = 400;
    let mut items: Vec<Value> = Vec::new();
    for (idx_zero, raw_part) in parts.iter().enumerate() {
        let i = idx_zero + 1;
        let part = raw_part.trim();
        if part.is_empty() {
            continue;
        }
        let lines: Vec<&str> = part.split('\n').collect();
        let mut title = String::new();
        let mut url = String::new();
        let mut authority = String::new();
        let mut has_content = false;
        let mut content_chars = 0usize;

        for &line in &lines {
            if title.is_empty() {
                if let Some(cap) = title_line_re().captures(line) {
                    if let Some(m) = cap.get(2) {
                        title = m.as_str().trim().to_owned();
                    }
                }
            }
            let st = line.trim();
            if let Some(rest) = st.strip_prefix("URL:") {
                url = rest.trim().to_owned();
            }
            if let Some(rest) = st.strip_prefix("Authority:") {
                authority = rest.trim().to_owned();
            }
            if line.contains("──── Full Page Content") {
                has_content = true;
            }
        }
        if has_content {
            let mut started = false;
            for &line in &lines {
                if started {
                    content_chars += char_len(line) + 1;
                } else if line.contains("──── Full Page Content") {
                    started = true;
                }
            }
        }

        let safe_title = if !title.is_empty() {
            sanitize_filename(&title, 60)
        } else {
            format!("result_{i}")
        };
        let filename = format!("search_{safe_id}_{i}_{safe_title}.txt");
        let filepath = join_path(persist_dir, &filename);

        let mut snippet = String::new();
        if has_content {
            let mut started = false;
            let mut buf: Vec<&str> = Vec::new();
            let mut buf_chars = 0usize;
            for &line in &lines {
                if started {
                    buf.push(line);
                    buf_chars += char_len(line);
                    if buf_chars > SNIPPET_CHARS {
                        break;
                    }
                } else if line.contains("──── Full Page Content") {
                    started = true;
                }
            }
            let joined = buf.join(" ");
            snippet = char_prefix(&joined, SNIPPET_CHARS).trim().to_owned();
        }

        let status = if has_content {
            format!("{} fetched", human_size(content_chars as i64))
        } else {
            "snippet only".to_owned()
        };
        let auth_line = if authority.is_empty() {
            String::new()
        } else {
            format!("\n    Authority: {authority}")
        };
        let index_head = format!("[{i}] {title}\n    URL: {url}");
        let index_tail = format!("\n    Status: {status}\n    File: {filepath}");
        let preview_line = if snippet.is_empty() {
            None
        } else {
            Some(format!("    Preview: {snippet}…"))
        };
        let mut entry_lines = vec![format!("{index_head}{auth_line}{index_tail}")];
        if let Some(ref pl) = preview_line {
            entry_lines.push(pl.clone());
        }

        items.push(json!({
            "filepath": filepath,
            "body": part,
            "tool": "web_search",
            "label": title,
            "authority": authority,
            "indexHead": index_head,
            "indexTail": index_tail,
            "previewLine": preview_line,
            "indexLines": entry_lines,
        }));
    }

    if items.len() < 2 {
        return None;
    }
    Some(json!({
        "headerLines": header_lines,
        "items": items,
    }))
}

/// Plan `search_files` split.
pub fn plan_search_files_split(content: &str, persist_dir: &str, safe_id: &str) -> Option<Value> {
    let lines: Vec<&str> = content.split('\n').collect();
    let blank_idx = lines.iter().position(|l| l.trim().is_empty())?;
    let header = lines[..blank_idx].join("\n");
    let body_start = blank_idx + 1;

    let mut group_order: Vec<String> = Vec::new();
    let mut file_groups: HashMap<String, Vec<&str>> = HashMap::new();
    let mut current_file: Option<String> = None;

    for &line in &lines[body_start..] {
        if line.trim().is_empty() {
            continue;
        }
        if line.trim() == "--" {
            if let Some(ref cf) = current_file {
                if let Some(vec) = file_groups.get_mut(cf) {
                    vec.push(line);
                }
            }
            continue;
        }
        let matched_file = grep_colon_re()
            .captures(line)
            .or_else(|| grep_dash_re().captures(line))
            .and_then(|c| c.get(1).map(|m| m.as_str().to_owned()));
        if let Some(fpath) = matched_file {
            current_file = Some(fpath.clone());
            if !file_groups.contains_key(&fpath) {
                group_order.push(fpath.clone());
            }
            file_groups.entry(fpath).or_default().push(line);
        } else if let Some(ref cf) = current_file {
            if let Some(vec) = file_groups.get_mut(cf) {
                vec.push(line);
            }
        }
    }

    if file_groups.len() < 2 {
        return None;
    }

    let header_lines = vec![format!(
        "{header}\nResults span {} files (total {}). Each file's matches saved separately — use read_files to read specific ones.\n",
        file_groups.len(),
        human_size(char_len(content) as i64)
    )];

    const PREVIEW_LINES: usize = 3;
    let mut items: Vec<Value> = Vec::new();
    for fpath in group_order {
        let match_lines = &file_groups[&fpath];
        let safe_fname = sanitize_filename(&fpath.replace(['/', '\\'], "_"), 60);
        let filename = format!("grep_{safe_id}_{safe_fname}.txt");
        let filepath = join_path(persist_dir, &filename);
        let file_content = match_lines.join("\n");
        let match_count = match_lines
            .iter()
            .filter(|ll| grep_match_count_re().is_match(ll))
            .count();
        let preview_lines: Vec<&str> = match_lines
            .iter()
            .take(PREVIEW_LINES * 2)
            .copied()
            .filter(|ll| !ll.trim().is_empty() && ll.trim() != "--")
            .take(PREVIEW_LINES)
            .collect();
        let preview = preview_lines.join("\n    ");
        items.push(json!({
            "filepath": filepath,
            "body": file_content,
            "tool": "search_files",
            "label": fpath,
            "indexLines": [format!("  {fpath}  ({match_count} matches)\n    File: {filepath}\n    {preview}")],
        }));
    }

    Some(json!({
        "headerLines": header_lines,
        "items": items,
    }))
}

/// Plan `find_files` split.
pub fn plan_find_files_split(content: &str, persist_dir: &str, safe_id: &str) -> Option<Value> {
    let matches: Vec<_> = find_header_re().captures_iter(content).collect();
    if matches.len() < 2 {
        return None;
    }
    let header_lines = vec![format!(
        "Batch find_files: {} searches saved to separate files (total {}). Use read_files to read individual search results.\n",
        matches.len(),
        human_size(char_len(content) as i64)
    )];
    const SNIPPET_LINES: usize = 5;
    let mut items: Vec<Value> = Vec::new();
    for (idx_zero, cap) in matches.iter().enumerate() {
        let i = idx_zero + 1;
        let full = cap.get(0).unwrap();
        let start = full.start();
        let end = if i < matches.len() {
            matches[i].get(0).unwrap().start()
        } else {
            content.len()
        };
        let section = content[start..end].trim_end();
        let pattern = cap.get(1).map_or("", |m| m.as_str());
        let in_path = cap.get(2).map_or("", |m| m.as_str());
        let found_count = cap.get(3).map_or("", |m| m.as_str());

        let safe_frag = sanitize_filename(
            &format!("{pattern}_{in_path}").replace(['/', '\\'], "_"),
            60,
        );
        let filename = format!("find_{safe_id}_{i}_{safe_frag}.txt");
        let filepath = join_path(persist_dir, &filename);
        let label = if !in_path.is_empty() {
            format!("{pattern} in {}", in_path.trim())
        } else {
            pattern.to_owned()
        };

        let sec_lines: Vec<&str> = section.split('\n').collect();
        let mut body_lines: Vec<&str> = Vec::new();
        let mut seen_blank = false;
        for &ln in sec_lines.iter().skip(1) {
            if !seen_blank {
                if ln.trim().is_empty() {
                    seen_blank = true;
                }
                continue;
            }
            if !ln.trim().is_empty() {
                body_lines.push(ln.trim());
            }
            if body_lines.len() >= SNIPPET_LINES {
                break;
            }
        }
        let header_display = if !in_path.is_empty() {
            format!("\"{pattern}\" in {}", in_path.trim())
        } else {
            format!("\"{pattern}\"")
        };
        let mut entry_lines = vec![format!(
            "[{i}] {header_display}  ({found_count} found)\n    File: {filepath}"
        )];
        if !body_lines.is_empty() {
            entry_lines.push(format!("    Preview:\n    {}", body_lines.join("\n    ")));
        }

        items.push(json!({
            "filepath": filepath,
            "body": section,
            "tool": "find_files",
            "label": label,
            "indexLines": entry_lines,
        }));
    }

    Some(json!({
        "headerLines": header_lines,
        "items": items,
    }))
}

fn parse_url_host_and_tail(url: &str) -> (String, String) {
    // Match urllib.parse.urlparse(url) netloc + path tail for HTTP/HTTPS URLs.
    let without_scheme = match url.find("://") {
        Some(pos) => &url[pos + 3..],
        None => {
            return (
                "url".to_owned(),
                url.trim_end_matches('/')
                    .rsplit('/')
                    .next()
                    .unwrap_or("")
                    .to_owned(),
            )
        }
    };
    // Strip query & fragment
    let no_frag = without_scheme.split('#').next().unwrap_or(without_scheme);
    let no_query = no_frag.split('?').next().unwrap_or(no_frag);
    let (netloc, path) = match no_query.find('/') {
        Some(pos) => (&no_query[..pos], &no_query[pos..]),
        None => (no_query, ""),
    };
    let host = if netloc.is_empty() { "url" } else { netloc };
    let path_tail = if path.is_empty() {
        ""
    } else {
        path.trim_end_matches('/').rsplit('/').next().unwrap_or("")
    };
    (host.to_owned(), path_tail.to_owned())
}

/// Plan `fetch_url` split.
pub fn plan_fetch_url_split(content: &str, persist_dir: &str, safe_id: &str) -> Option<Value> {
    let matches: Vec<_> = fetch_header_re().captures_iter(content).collect();
    if matches.len() < 2 {
        return None;
    }
    let header_lines = vec![format!(
        "Fetched {} URLs saved to separate files (total {}). Use read_files to read individual pages.\n",
        matches.len(),
        human_size(char_len(content) as i64)
    )];
    const SNIPPET_CHARS: usize = 300;
    let mut items: Vec<Value> = Vec::new();
    for (idx_zero, cap) in matches.iter().enumerate() {
        let i = idx_zero + 1;
        let start = cap.get(0).unwrap().start();
        let end = if i < matches.len() {
            matches[i].get(0).unwrap().start()
        } else {
            content.len()
        };
        let body = content[start..end].trim_end();
        let ok_url = cap.get(1).map(|m| m.as_str());
        let reported_chars = cap.get(2).map_or("", |m| m.as_str());
        let fail_url = cap.get(3).map(|m| m.as_str());
        let url = ok_url.or(fail_url).unwrap_or("");
        let (host, path_tail) = parse_url_host_and_tail(url);
        let frag_src = if path_tail.is_empty() {
            host
        } else {
            format!("{host}_{path_tail}")
        };
        let safe_frag = sanitize_filename(&frag_src, 60);
        let filename = format!("fetch_{safe_id}_{i}_{safe_frag}.txt");
        let filepath = join_path(persist_dir, &filename);

        let snippet_src = match body.find("\n\n") {
            Some(nl) => &body[nl + 2..],
            None => body,
        };
        let mut snippet = char_prefix(snippet_src, SNIPPET_CHARS).trim().to_owned();
        if char_len(snippet_src) > SNIPPET_CHARS {
            snippet.push('…');
        }
        let status = if ok_url.is_some() {
            format!("OK, {reported_chars} chars")
        } else {
            "FAILED".to_owned()
        };
        let mut entry_lines = vec![format!(
            "[{i}] {url}\n    Status: {status}\n    File: {filepath}"
        )];
        if !snippet.is_empty() {
            let indented = snippet.replace('\n', "\n    ");
            entry_lines.push(format!("    Preview: {indented}"));
        }

        items.push(json!({
            "filepath": filepath,
            "body": body,
            "tool": "fetch_url",
            "label": url,
            "indexLines": entry_lines,
        }));
    }

    Some(json!({
        "headerLines": header_lines,
        "items": items,
    }))
}

fn default_newline_preview(content: &str, preview_chars: usize) -> String {
    let preview = char_prefix(content, preview_chars);
    if let Some(last_nl) = preview.rfind('\n') {
        if char_len(&preview[..last_nl]) > preview_chars / 2 {
            return preview[..last_nl].to_owned();
        }
    }
    preview.to_owned()
}

pub fn generate_web_search_preview(content: &str, preview_chars: usize) -> String {
    if !result_one_re().is_match(content) {
        return default_newline_preview(content, preview_chars);
    }
    let parts: Vec<&str> = content.split(SEP).collect();
    let mut preview_parts: Vec<String> = Vec::new();
    const CONTENT_SNIPPET_CHARS: usize = 500;
    const HEADER_MAX_CHARS: usize = 300;

    for raw_part in parts {
        let part = raw_part.trim();
        if part.is_empty() {
            continue;
        }
        let lines: Vec<&str> = part.split('\n').collect();
        let mut header_lines: Vec<&str> = Vec::new();
        let mut content_start: Option<usize> = None;
        for (j, &line) in lines.iter().enumerate() {
            if line.contains("──── Full Page Content") || line.contains("────") {
                content_start = Some(j + 1);
                break;
            }
            header_lines.push(line);
        }
        let header_joined = header_lines.join("\n");
        let header_trimmed = header_joined.trim();
        let header = if char_len(header_trimmed) > HEADER_MAX_CHARS {
            format!("{}…", char_prefix(header_trimmed, HEADER_MAX_CHARS))
        } else {
            header_trimmed.to_owned()
        };

        if let Some(cs) = content_start {
            if cs > 0 && cs < lines.len() {
                let full_text = lines[cs..].join("\n");
                let mut snippet = char_prefix(&full_text, CONTENT_SNIPPET_CHARS)
                    .trim_end()
                    .to_owned();
                let half_byte = char_prefix(&snippet, CONTENT_SNIPPET_CHARS / 2).len();
                if let Some(rel_nl) = snippet[half_byte..].rfind('\n') {
                    let abs_nl = half_byte + rel_nl;
                    if abs_nl > 0 {
                        snippet.truncate(abs_nl);
                    }
                }
                preview_parts.push(format!("{header}\n    Content snippet: {snippet}\n    ..."));
                continue;
            }
        }
        preview_parts.push(header);
    }

    if !preview_parts.is_empty() {
        return preview_parts.join("\n\n");
    }
    default_newline_preview(content, preview_chars)
}

pub fn format_single_persist_result(content: &str, filepath: &str, preview_chars: usize) -> String {
    let preview = default_newline_preview(content, preview_chars);
    format!(
        "[Persisted to: {filepath}]\n\
Output too large ({}). Full output saved to: {filepath}\n\
Use read_files to access the full content if needed.\n\n\
Preview:\n\
{preview}\n",
        human_size(char_len(content) as i64)
    )
}
