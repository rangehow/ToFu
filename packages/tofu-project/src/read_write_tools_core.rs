//! Pure-Rust filesystem, formatting, validation, and planning helpers for
//! `read_tools.py`, `write_tools/_ops.py`, and `tools.py`.
//!
//! Zero `unsafe`, zero new crates.

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::error::{ProjectError, ProjectResult};
use crate::read_tools_core::extract_symbols;
use crate::scanner_config_core::fmt_size as fmt_size_i64;

fn fmt_size(n: u64) -> String {
    fmt_size_i64(n as i64)
}

// ═══════════════════════════════════════════════════════════════════════════
//  Shared helpers
// ═══════════════════════════════════════════════════════════════════════════

fn estimate_lines(size_bytes: u64, ext: &str) -> u64 {
    if size_bytes == 0 {
        return 0;
    }
    let avg: u64 = match ext {
        ".py" | ".rb" | ".sh" | ".bash" | ".zsh" | ".yaml" | ".yml" | ".toml" | ".ini" | ".cfg" => {
            35
        }
        ".js" | ".jsx" | ".ts" | ".tsx" | ".java" | ".go" | ".rs" | ".c" | ".cpp" | ".cc"
        | ".h" | ".hpp" | ".cs" | ".swift" | ".kt" | ".scala" => 40,
        ".html" | ".htm" | ".xml" | ".svg" | ".vue" | ".svelte" => 55,
        ".css" | ".scss" | ".sass" | ".less" => 32,
        ".json" | ".jsonl" | ".ndjson" => 45,
        ".md" | ".markdown" | ".rst" | ".txt" => 60,
        ".csv" | ".tsv" => 80,
        ".sql" => 45,
        _ => 42,
    };
    (size_bytes / avg).max(1)
}

fn relpath_posix(full: &Path, base: &Path) -> String {
    let f_parts: Vec<String> = full
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    let b_parts: Vec<String> = base
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    let mut common = 0usize;
    while common < f_parts.len() && common < b_parts.len() && f_parts[common] == b_parts[common] {
        common += 1;
    }
    let mut rel: Vec<String> = Vec::new();
    for _ in common..b_parts.len() {
        rel.push("..".to_string());
    }
    for p in &f_parts[common..] {
        rel.push(p.clone());
    }
    if rel.is_empty() {
        ".".to_string()
    } else {
        rel.join("/")
    }
}

fn format_utc_stamp(secs: u64) -> String {
    // Civil date from Unix days (Howard Hinnant's algorithm, pure integer).
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hh = rem / 3600;
    let mm = (rem % 3600) / 60;
    let ss = rem % 60;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let yr = if m <= 2 { y + 1 } else { y };
    format!("{yr:04}{m:02}{d:02}-{hh:02}{mm:02}{ss:02}")
}

fn fail_tag(kind: Option<&str>) -> String {
    match kind {
        Some(k) if !k.is_empty() => format!(" [{k}]"),
        _ => String::new(),
    }
}

fn is_path_within(root: &Path, child: &Path) -> bool {
    child == root || child.starts_with(root)
}

// ═══════════════════════════════════════════════════════════════════════════
//  read_tools
// ═══════════════════════════════════════════════════════════════════════════

#[allow(clippy::too_many_arguments)]
pub fn rt_render_list_dir(
    rel_path: &str,
    entries: &[Value],
    mut truncated: bool,
    scanned: i64,
    char_limit: usize,
    shell_compatible: bool,
    is_root: bool,
    project_summary: Option<&Value>,
    binary_exts: &[String],
) -> String {
    let bin_set: HashSet<&str> = binary_exts.iter().map(String::as_str).collect();
    let mut dirs_out: Vec<String> = Vec::new();
    let mut files_out: Vec<String> = Vec::new();
    let mut output_chars: usize = 0;

    for entry in entries {
        let name = entry.get("name").and_then(Value::as_str).unwrap_or("");
        let is_dir = entry
            .get("is_dir")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let is_file = entry
            .get("is_file")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let is_symlink = entry
            .get("is_symlink")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let rendered = if is_dir {
            format!("  {name}/")
        } else if is_file {
            let sz = entry.get("size").and_then(Value::as_u64).unwrap_or(0);
            let ext = Path::new(name)
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| format!(".{}", e.to_ascii_lowercase()))
                .unwrap_or_default();
            if !bin_set.contains(ext.as_str()) && sz > 0 {
                let lc = estimate_lines(sz, &ext);
                format!("  {name} ({lc}L, {})", fmt_size(sz))
            } else {
                format!("  {name} ({})", fmt_size(sz))
            }
        } else {
            let kind = if is_symlink { "symlink" } else { "special" };
            format!("  {name} [{kind}]")
        };
        if is_dir {
            dirs_out.push(rendered.clone());
        } else {
            files_out.push(rendered.clone());
        }
        output_chars += rendered.chars().count() + 1;
        if output_chars >= char_limit {
            if is_dir {
                dirs_out.pop();
            } else {
                files_out.pop();
            }
            truncated = true;
            break;
        }
    }

    let display_rel = if rel_path.is_empty() { "." } else { rel_path };
    let mut result = format!("Directory: {display_rel}\n\n");
    if !dirs_out.is_empty() {
        result.push_str("Directories:\n");
        result.push_str(&dirs_out.join("\n"));
        result.push_str("\n\n");
    }
    if !files_out.is_empty() {
        result.push_str("Files:\n");
        result.push_str(&files_out.join("\n"));
    }
    if dirs_out.is_empty() && files_out.is_empty() {
        result.push_str("(empty or all files ignored)");
    }
    if truncated {
        let count = dirs_out.len() + files_out.len();
        result.push_str(&format!(
            "\n\n… [listing truncated: scanned at most {scanned} entries; returned {count}. Use a narrower relative path.]"
        ));
    }
    if !shell_compatible && is_root {
        if let Some(summary) = project_summary.and_then(Value::as_object) {
            let fc = summary
                .get("fileCount")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let dc = summary.get("dirCount").and_then(Value::as_i64).unwrap_or(0);
            let ts = summary
                .get("totalSize")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            if fc > 0 {
                result.push_str("\n\n── Project Summary ──\n");
                result.push_str(&format!("Total: {fc} files, {dc} dirs, {}\n", fmt_size(ts)));
                if let Some(langs) = summary.get("languages").and_then(Value::as_object) {
                    if !langs.is_empty() {
                        let mut pairs: Vec<(&str, i64)> = langs
                            .iter()
                            .filter_map(|(k, v)| v.as_i64().map(|c| (k.as_str(), c)))
                            .collect();
                        pairs.sort_by_key(|a| std::cmp::Reverse(a.1));
                        let parts: Vec<String> = pairs
                            .into_iter()
                            .take(8)
                            .map(|(ext, c)| format!("{ext}: {c}"))
                            .collect();
                        result.push_str(&format!("Languages: {}\n", parts.join(", ")));
                    }
                }
            }
        }
    }
    result
}

pub fn rt_validate_line_range(path: &str, start_line: &Value, end_line: &Value) -> String {
    for (name, val) in [("start_line", start_line), ("end_line", end_line)] {
        if val.is_null() {
            continue;
        }
        if val.is_boolean() {
            let py_repr = if val.as_bool().unwrap_or(false) {
                "True"
            } else {
                "False"
            };
            return format!(
                "Error: {name} must be a positive 1-based integer for {path}; got {py_repr}."
            );
        }
        if let Some(n) = val.as_i64() {
            if n < 1 {
                return format!(
                    "Error: {name} must be a positive 1-based integer for {path}; got {n}."
                );
            }
        } else {
            let py_repr = match val {
                Value::String(s) => format!("'{s}'"),
                other => other.to_string(),
            };
            return format!(
                "Error: {name} must be a positive 1-based integer for {path}; got {py_repr}."
            );
        }
    }
    String::new()
}

pub fn rt_binary_sniff(head_b64: &str) -> ProjectResult<bool> {
    let bytes = B64
        .decode(head_b64)
        .map_err(|e| ProjectError::value(format!("invalid base64: {e}")))?;
    if bytes.is_empty() {
        return Ok(false);
    }
    if bytes.contains(&0) {
        return Ok(true);
    }
    let nontext = bytes
        .iter()
        .filter(|&&b| b < 8 || (13 < b && b < 32 && b != 27))
        .count();
    Ok((nontext as f64) > (bytes.len() as f64) * 0.30)
}

#[allow(clippy::too_many_arguments)]
pub fn rt_slice_text_lines(
    mode: &str,
    text: &str,
    display_name: &str,
    start_line: Option<i64>,
    end_line: Option<i64>,
    size_bytes: u64,
    ext: &str,
    page_part: &str,
    max_chars: usize,
    ref_id: &str,
) -> Value {
    let has_range = start_line.is_some() || end_line.is_some();
    if mode == "absolute" {
        let body = match text.split_once("\n\n") {
            Some((_, rest)) => rest,
            None => text,
        };
        let lines: Vec<&str> = body.lines().collect();
        let total = lines.len();
        let s_1 = start_line.unwrap_or(1).max(1) as usize;
        let s = s_1.saturating_sub(1);
        let e = match end_line {
            Some(v) if v > 0 => (v as usize).min(total),
            _ => total,
        };
        if s >= e {
            let req_s = start_line.unwrap_or(1);
            let req_e = end_line.unwrap_or(total as i64);
            return json!({
                "ok": false,
                "rendered": format!("Error: requested line range {req_s}-{req_e} is empty or out of bounds for {display_name} ({total} lines)."),
            });
        }
        let sliced = lines[s..e].join("\n");
        return json!({
            "ok": true,
            "rendered": format!("File: {display_name} (lines {}-{e} of {total})\n{sliced}", s + 1),
        });
    }

    if mode == "attachment" {
        let lines: Vec<&str> = text.split('\n').collect();
        let total = lines.len();
        if has_range {
            let s_1 = start_line.unwrap_or(1).max(1) as usize;
            let s = s_1.saturating_sub(1);
            let e = match end_line {
                Some(v) if v > 0 => (v as usize).min(total),
                _ => total,
            };
            if s >= e {
                let req_s = start_line.unwrap_or(1);
                let req_e = end_line.unwrap_or(total as i64);
                return json!({
                    "ok": false,
                    "rendered": format!("Error: requested line range {req_s}-{req_e} is empty or out of bounds for {display_name} ({total} lines)."),
                });
            }
            let header = format!(
                "File: {display_name} (user-uploaded attachment{page_part}, lines {}-{e} of {total})\n",
                s + 1
            );
            return json!({"ok": true, "rendered": format!("{header}{}", lines[s..e].join("\n"))});
        }
        let char_count = text.chars().count();
        if char_count > max_chars {
            let byte_end = text
                .char_indices()
                .nth(max_chars)
                .map(|(i, _)| i)
                .unwrap_or(text.len());
            let mut cut = &text[..byte_end];
            if let Some(nl) = cut.rfind('\n') {
                if nl > 0 {
                    cut = &cut[..nl];
                }
            }
            let shown_lines = cut.matches('\n').count() + 1;
            let remaining = total.saturating_sub(shown_lines);
            let header = format!(
                "File: {display_name} (user-uploaded attachment{page_part}, {total} lines) [showing first {shown_lines} lines]\n"
            );
            let rendered = format!(
                "{header}{cut}\n\n… [{remaining} more lines not shown. Call read_files again with path=\"{ref_id}\" and start_line={} (optionally end_line) to continue reading.]",
                shown_lines + 1
            );
            return json!({"ok": true, "rendered": rendered});
        }
        let header =
            format!("File: {display_name} (user-uploaded attachment{page_part}, {total} lines)\n");
        return json!({"ok": true, "rendered": format!("{header}{text}")});
    }

    // mode == "project"
    if has_range {
        // Match Python f.readlines() (splits on \n keeping \n).
        let all_lines: Vec<&str> = text.split_inclusive('\n').collect();
        let total = all_lines.len();
        let s_1 = start_line.unwrap_or(1).max(1) as usize;
        let s = s_1.saturating_sub(1);
        let e = match end_line {
            Some(v) if v > 0 => (v as usize).min(total),
            _ => total,
        };
        if s >= e {
            let req_s = start_line.unwrap_or(1);
            let req_e = end_line.unwrap_or(total as i64);
            return json!({
                "ok": false,
                "rendered": format!("Error: requested line range {req_s}-{req_e} is empty or out of bounds for {display_name} ({total} lines)."),
            });
        }
        let body: String = all_lines[s..e].concat();
        let header = format!("File: {display_name} (lines {}-{e} of {total})\n", s + 1);
        return json!({"ok": true, "header": header, "body": body});
    }

    let total = text.matches('\n').count() + 1;
    let mut header = format!(
        "File: {display_name} ({total} lines, {})\n",
        fmt_size(size_bytes)
    );
    let sym_toc = extract_symbols(text, ext, 20);
    if !sym_toc.is_empty() {
        header.push_str(&sym_toc);
    }
    json!({"ok": true, "header": header, "body": text})
}

pub fn rt_normalize_read_specs(reads: &[Value]) -> Value {
    let mut out_specs: Vec<Value> = Vec::with_capacity(reads.len());
    let mut swapped_paths: Vec<String> = Vec::new();
    let mut swapped_log: Vec<Value> = Vec::new();

    for spec in reads {
        let Some(obj) = spec.as_object() else {
            out_specs.push(spec.clone());
            continue;
        };
        let mut norm = obj.clone();
        for key in ["start_line", "end_line"] {
            if let Some(v) = norm.get(key).cloned() {
                if v.is_null() {
                    continue;
                }
                if v.is_boolean() {
                    norm.insert(key.to_string(), json!(0));
                    continue;
                }
                if v.is_i64() || v.is_u64() {
                    continue;
                }
                let parsed = match &v {
                    Value::String(s) => s.trim().parse::<i64>().ok(),
                    Value::Number(n) => n.as_f64().map(|f| f as i64),
                    _ => None,
                };
                norm.insert(key.to_string(), json!(parsed.unwrap_or(0)));
            }
        }
        let sl = norm.get("start_line").and_then(Value::as_i64);
        let el = norm.get("end_line").and_then(Value::as_i64);
        if let (Some(s), Some(e)) = (sl, el) {
            if s > 0 && e > 0 && s > e {
                norm.insert("start_line".to_string(), json!(e));
                norm.insert("end_line".to_string(), json!(s));
                let p = norm.get("path").and_then(Value::as_str).unwrap_or("?");
                swapped_paths.push(format!("{p} ({s}→{e} read as {e}-{s})"));
                swapped_log.push(json!({"path": p, "orig_start": s, "orig_end": e}));
            }
        }
        out_specs.push(Value::Object(norm));
    }

    json!({
        "reads": out_specs,
        "swapped_paths": swapped_paths,
        "swapped_log": swapped_log,
    })
}

pub fn rt_chunk_paths(
    paths: &[String],
    byte_budget: usize,
    count_budget: usize,
) -> Vec<Vec<String>> {
    let mut chunks: Vec<Vec<String>> = Vec::new();
    let mut cur: Vec<String> = Vec::new();
    let mut cur_bytes: usize = 0;
    for p in paths {
        let need = p.len() + 1;
        if !cur.is_empty() && (cur_bytes + need > byte_budget || cur.len() >= count_budget) {
            chunks.push(cur);
            cur = Vec::new();
            cur_bytes = 0;
        }
        cur.push(p.clone());
        cur_bytes += need;
    }
    if !cur.is_empty() {
        chunks.push(cur);
    }
    chunks
}

pub fn rt_pick_index_profile(
    probe_dt: f64,
    probe_fast_s: f64,
    total_bytes: u64,
    content_bytes: u64,
) -> (usize, usize) {
    if probe_dt >= probe_fast_s {
        (8, 600)
    } else if total_bytes > content_bytes {
        (8, 1500)
    } else {
        (2, 100_000)
    }
}

pub fn rt_parse_count_lines(stdout: &str) -> Value {
    let mut files: Vec<Value> = Vec::new();
    let mut total: i64 = 0;
    for line in stdout.lines() {
        let Some((path, num)) = line.rsplit_once(':') else {
            continue;
        };
        let Ok(count) = num.trim().parse::<i64>() else {
            continue;
        };
        if path.is_empty() || count <= 0 {
            continue;
        }
        files.push(json!([path, count, 0, 0]));
        total += count;
    }
    json!({"files": files, "total": total})
}

pub fn rt_canonicalize_find_pattern(pattern: &str) -> String {
    let mut rest = pattern;
    while let Some(stripped) = rest.strip_prefix("**/") {
        rest = stripped;
    }
    if !rest.contains('/') {
        rest.to_string()
    } else {
        pattern.to_string()
    }
}

#[allow(clippy::too_many_arguments)]
pub fn rt_build_fd_cmd(
    fd_bin: &str,
    target: &str,
    base: &str,
    pattern: &str,
    cap: usize,
    case_sensitive: bool,
    respect_project_ignores: bool,
    ignore_dirs: &[String],
) -> Vec<String> {
    let mut cmd = vec![
        fd_bin.to_string(),
        "-g".to_string(),
        pattern.to_string(),
        target.to_string(),
        "--type".to_string(),
        "f".to_string(),
        "--max-results".to_string(),
        cap.to_string(),
        if case_sensitive {
            "--case-sensitive".to_string()
        } else {
            "--ignore-case".to_string()
        },
        "--hidden".to_string(),
    ];
    if respect_project_ignores {
        let mut sorted: Vec<&str> = ignore_dirs.iter().map(String::as_str).collect();
        sorted.sort_unstable();
        for d in sorted {
            cmd.push("--exclude".to_string());
            cmd.push(d.to_string());
        }
        if !base.is_empty() {
            let gi = Path::new(base).join(".gitignore");
            let gitdir = Path::new(base).join(".git");
            if gi.is_file() && !gitdir.is_dir() {
                cmd.push("--ignore-file".to_string());
                cmd.push(gi.to_string_lossy().into_owned());
            }
        }
    } else {
        cmd.push("--no-ignore".to_string());
    }
    cmd
}

pub fn rt_parse_fd_output(stdout: &str, target: &str, base: &str, cap: usize) -> Vec<Value> {
    let target_p = Path::new(target);
    let base_p = Path::new(base);
    let mut out = Vec::new();
    for line in stdout.trim().split('\n') {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if out.len() >= cap {
            break;
        }
        let full = if Path::new(trimmed).is_absolute() {
            PathBuf::from(trimmed)
        } else {
            target_p.join(trimmed)
        };
        let rel = relpath_posix(&full, base_p);
        let sz = fs::metadata(&full).map(|m| m.len()).unwrap_or(0);
        out.push(json!([rel, sz]));
    }
    out
}

pub fn rt_render_find_results(
    pattern: &str,
    rel_path: Option<&str>,
    matches: &[Value],
    cap: usize,
    shell_output: bool,
) -> String {
    if matches.is_empty() {
        return if shell_output {
            String::new()
        } else {
            format!("No files matching: {pattern}")
        };
    }
    let mut real_matches: Vec<(String, u64)> = Vec::new();
    let mut notices: Vec<String> = Vec::new();
    for row in matches {
        let Some(arr) = row.as_array() else {
            continue;
        };
        if arr.len() < 2 {
            continue;
        }
        if arr[0].is_null() {
            if let Some(msg) = arr[1].as_str() {
                notices.push(msg.to_string());
            }
        } else if let Some(rel) = arr[0].as_str() {
            let sz = arr[1].as_u64().unwrap_or(0);
            real_matches.push((rel.to_string(), sz));
        }
    }
    let was_capped = real_matches.len() > cap;
    real_matches.truncate(cap);
    let capped_notice = if was_capped {
        format!("[results capped at {cap}; narrow the pattern or path]")
    } else {
        String::new()
    };

    if shell_output {
        let requested = rel_path.unwrap_or(".");
        let dot_prefixed = requested == "." || requested.starts_with("./");
        let mut lines: Vec<String> = real_matches
            .iter()
            .map(|(rel, _)| {
                if dot_prefixed && !rel.starts_with("./") {
                    format!("./{rel}")
                } else {
                    rel.clone()
                }
            })
            .collect();
        for n in notices {
            lines.push(format!("find: {n}"));
        }
        if !capped_notice.is_empty() {
            lines.push(format!("find: {capped_notice}"));
        }
        return lines.join("\n");
    }

    let mut hdr = format!("Files matching \"{pattern}\"");
    if let Some(rp) = rel_path {
        if !rp.is_empty() {
            hdr.push_str(&format!(" in {rp}"));
        }
    }
    let mut rendered: Vec<String> = real_matches
        .iter()
        .map(|(rel, sz)| format!("  {rel} ({})", fmt_size(*sz)))
        .collect();
    for n in notices {
        rendered.push(format!("  {n}"));
    }
    if !capped_notice.is_empty() {
        rendered.push(format!("  {capped_notice}"));
    }
    format!(
        "{hdr} ({} found):\n\n{}",
        real_matches.len(),
        rendered.join("\n")
    )
}

// ═══════════════════════════════════════════════════════════════════════════
//  write_tools/_ops
// ═══════════════════════════════════════════════════════════════════════════

fn sweep_salvage_dir(root_p: &Path, now_s: f64, ttl_sec: f64, max_files: usize) {
    if let Ok(rd) = fs::read_dir(root_p) {
        let mut survivors: Vec<(f64, PathBuf)> = Vec::new();
        for entry in rd.flatten() {
            let p = entry.path();
            let Ok(meta) = fs::metadata(&p) else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let mtime = meta.mtime() as f64 + (meta.mtime_nsec() as f64 / 1_000_000_000.0);
            if now_s - mtime > ttl_sec {
                let _ = fs::remove_file(&p);
            } else {
                survivors.push((mtime, p));
            }
        }
        if survivors.len() > max_files {
            survivors.sort_by(|a, b| a.0.total_cmp(&b.0));
            let excess = survivors.len() - max_files;
            for (_, p) in survivors.into_iter().take(excess) {
                let _ = fs::remove_file(&p);
            }
        }
    }
}

pub fn wt_salvage_failed_content(
    content: &str,
    rel_path: &str,
    root: &str,
    max_bytes: usize,
    ttl_sec: f64,
    max_files: usize,
    sweep_only: bool,
) -> Value {
    let now_dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let root_p = Path::new(root);
    if sweep_only {
        sweep_salvage_dir(root_p, now_dur.as_secs_f64(), ttl_sec, max_files);
        return json!({"staged": "", "note": ""});
    }
    if content.is_empty() {
        return json!({"staged": "", "note": ""});
    }
    let data = content.as_bytes();
    if data.len() > max_bytes {
        return json!({"staged": "", "note": "", "too_large": true, "size": data.len()});
    }
    if fs::create_dir_all(root_p).is_err() {
        return json!({"staged": "", "note": ""});
    }
    let _ = fs::set_permissions(root_p, fs::Permissions::from_mode(0o700));

    let base_name = Path::new(rel_path)
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("payload");
    let hint: String = base_name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .take(30)
        .collect();
    let ts = format_utc_stamp(now_dur.as_secs());
    let pid = std::process::id();
    let nanos = now_dur.subsec_nanos();

    let mut staged_path = PathBuf::new();
    let mut created = false;
    for attempt in 0u32..64 {
        let candidate = root_p.join(format!("{ts}-{hint}-{pid}-{nanos:09x}-{attempt:02x}.tmp"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&candidate)
        {
            Ok(mut f) => {
                if f.write_all(data).is_err() {
                    let _ = fs::remove_file(&candidate);
                    return json!({"staged": "", "note": ""});
                }
                let _ = fs::set_permissions(&candidate, fs::Permissions::from_mode(0o600));
                staged_path = candidate;
                created = true;
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return json!({"staged": "", "note": ""}),
        }
    }
    if !created {
        return json!({"staged": "", "note": ""});
    }

    sweep_salvage_dir(root_p, now_dur.as_secs_f64(), ttl_sec, max_files);

    let staged = staged_path.to_string_lossy().into_owned();
    let size = data.len();
    let note = format!(
        " Your content ({size} bytes) was NOT lost — it was staged to '{staged}'. Recover it WITHOUT re-generating: run_command(command=\"mv '{staged}' '<intended-target-file>'\"). Or retry write_file with a corrected path and the full content."
    );
    json!({"staged": staged, "note": note, "size": size})
}

pub fn wt_dedupe_target(target: &str, now_ms: i64) -> String {
    let p = Path::new(target);
    if !p.exists() && p.symlink_metadata().is_err() {
        return target.to_string();
    }
    let (stem, ext) = match p.file_name().and_then(|n| n.to_str()) {
        Some(name) => match name.rfind('.') {
            Some(idx) if idx > 0 => {
                let parent = p
                    .parent()
                    .map(|d| d.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let prefix = if parent.is_empty() {
                    name[..idx].to_string()
                } else {
                    format!("{parent}/{}", &name[..idx])
                };
                (prefix, name[idx..].to_string())
            }
            _ => (target.to_string(), String::new()),
        },
        None => (target.to_string(), String::new()),
    };
    for n in 1..1000 {
        let cand = format!("{stem} ({n}){ext}");
        let cp = Path::new(&cand);
        if !cp.exists() && cp.symlink_metadata().is_err() {
            return cand;
        }
    }
    format!("{stem} ({now_ms}){ext}")
}

pub fn wt_check_upload_inside_roots(abs_path: &str, roots: &[String]) -> bool {
    for root in roots {
        let norm = root.trim_end_matches('/');
        let norm_root = if norm.is_empty() { root.as_str() } else { norm };
        if abs_path == norm_root
            || (abs_path.starts_with(norm_root)
                && abs_path.as_bytes().get(norm_root.len()) == Some(&b'/'))
        {
            return true;
        }
    }
    false
}

pub fn wt_diff_result_dict(rel_path: &str, comp: &Value, description: &str, guard: &str) -> Value {
    let new_content = comp
        .get("new_content")
        .and_then(Value::as_str)
        .unwrap_or("");
    let search = comp.get("search").and_then(Value::as_str).unwrap_or("");
    let old_lines = comp.get("old_lines").and_then(Value::as_i64).unwrap_or(0);
    let replace_all = comp
        .get("replace_all")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let count = comp.get("count").and_then(Value::as_i64).unwrap_or(0);
    let new_lines = new_content.matches('\n').count() as i64 + 1;
    let diff_lines = search.split('\n').count() as i64;
    let mut m = Map::new();
    m.insert("ok".into(), json!(true));
    m.insert("action".into(), json!("apply_diff"));
    m.insert("path".into(), json!(rel_path));
    m.insert("linesChanged".into(), json!(diff_lines));
    m.insert("oldLines".into(), json!(old_lines));
    m.insert("newLines".into(), json!(new_lines));
    m.insert("description".into(), json!(description));
    if replace_all && count > 1 {
        m.insert("replacedCount".into(), json!(count));
    }
    if !guard.is_empty() {
        m.insert("syntaxWarning".into(), json!(guard));
    }
    Value::Object(m)
}

pub fn wt_format_apply_diffs_report(
    total: usize,
    blocked: bool,
    pre_strings: &Map<String, Value>,
    outcomes: &[Value],
) -> String {
    let mut strings: std::collections::BTreeMap<usize, String> = std::collections::BTreeMap::new();
    let mut ok_count: usize = 0;
    let mut fail_count: usize = 0;
    let mut partial_count: usize = 0;

    for (k, v) in pre_strings {
        if let (Ok(idx), Some(s)) = (k.parse::<usize>(), v.as_str()) {
            strings.insert(idx, s.to_string());
            fail_count += 1;
        }
    }

    for item in outcomes {
        let idx = item.get("i").and_then(Value::as_u64).unwrap_or(0) as usize;
        let rp = item.get("rp").and_then(Value::as_str).unwrap_or("");
        let desc = item.get("desc").and_then(Value::as_str).unwrap_or("");
        let res = item.get("result").unwrap_or(&Value::Null);
        let ok = res.get("ok").and_then(Value::as_bool).unwrap_or(false);
        if res
            .get("mutationApplied")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            partial_count += 1;
        }
        if ok {
            ok_count += 1;
            let path = res.get("path").and_then(Value::as_str).unwrap_or(rp);
            let lines_changed = res.get("linesChanged").and_then(Value::as_i64).unwrap_or(0);
            let old_lines = res.get("oldLines").and_then(Value::as_i64).unwrap_or(0);
            let new_lines = res.get("newLines").and_then(Value::as_i64).unwrap_or(0);
            let extra = match res.get("replacedCount").and_then(Value::as_i64) {
                Some(rc) if rc > 0 => format!(" [{rc} occurrences]"),
                _ => String::new(),
            };
            let desc_part = if desc.is_empty() {
                String::new()
            } else {
                format!(" — {desc}")
            };
            let blk_part = if blocked {
                " (would apply — batch rejected, nothing written)"
            } else {
                ""
            };
            strings.insert(
                idx,
                format!(
                    "[{idx}] OK {path}: {lines_changed} lines changed ({old_lines}L → {new_lines}L){extra}{desc_part}{blk_part}"
                ),
            );
        } else {
            fail_count += 1;
            let tag = fail_tag(res.get("errorKind").and_then(Value::as_str));
            let err = res.get("error").and_then(Value::as_str).unwrap_or("");
            strings.insert(idx, format!("[{idx}] FAIL {rp}{tag}: {err}"));
        }
    }

    let lines: Vec<String> = (1..=total)
        .filter_map(|i| strings.get(&i).cloned())
        .collect();
    let header = if blocked {
        format!(
            "Atomic batch rejected: {fail_count} of {} edits failed — NO files were modified. Fix the FAIL edits and re-send the whole batch, or re-send with atomic=false to apply the edits that already match.",
            ok_count + fail_count
        )
    } else {
        let mut h = format!("Applied {ok_count}/{} edits", ok_count + fail_count);
        if fail_count > 0 {
            h.push_str(&format!(" ({fail_count} failed)"));
        }
        if partial_count > 0 {
            h = h.replacen("Applied ", "Completed ", 1);
            h.push_str(&format!(
                "; {partial_count} edits were applied without confirmed undo"
            ));
        }
        h
    };
    format!("{header}\n{}", lines.join("\n"))
}

pub fn wt_format_edit_file_report(
    total: usize,
    rejected: bool,
    pre_strings: &Map<String, Value>,
    outcomes: &[Value],
    warnings: &Map<String, Value>,
) -> String {
    let mut strings: std::collections::BTreeMap<usize, String> = std::collections::BTreeMap::new();
    let mut ok_count: usize = 0;
    let mut fail_count: usize = 0;
    let mut partial_count: usize = 0;
    let mut skipped_count: usize = 0;

    for (k, v) in pre_strings {
        if let (Ok(idx), Some(s)) = (k.parse::<usize>(), v.as_str()) {
            strings.insert(idx, s.to_string());
            fail_count += 1;
        }
    }

    for item in outcomes {
        let idx = item.get("i").and_then(Value::as_u64).unwrap_or(0) as usize;
        let rp = item.get("rp").and_then(Value::as_str).unwrap_or("");
        let desc = item.get("desc").and_then(Value::as_str).unwrap_or("");
        if item
            .get("skipped")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            skipped_count += 1;
            strings.insert(
                idx,
                format!(
                    "[{idx}] SKIP {rp} [replace]: Not applied because atomic preflight failed."
                ),
            );
            continue;
        }
        let res = item.get("result").unwrap_or(&Value::Null);
        let ok = res.get("ok").and_then(Value::as_bool).unwrap_or(false);
        if res
            .get("mutationApplied")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            partial_count += 1;
        }
        if ok {
            ok_count += 1;
            let path = res.get("path").and_then(Value::as_str).unwrap_or(rp);
            let lines_changed = res.get("linesChanged").and_then(Value::as_i64).unwrap_or(0);
            let old_lines = res.get("oldLines").and_then(Value::as_i64).unwrap_or(0);
            let new_lines = res.get("newLines").and_then(Value::as_i64).unwrap_or(0);
            let mut detail = format!("{lines_changed} lines changed");
            if let Some(rc) = res.get("replacedCount").and_then(Value::as_i64) {
                if rc > 0 {
                    detail.push_str(&format!(" [{rc} occurrences]"));
                }
            }
            let extra = match res.get("syntaxWarning").and_then(Value::as_str) {
                Some(w) if !w.is_empty() => format!(" {w}"),
                _ => String::new(),
            };
            let desc_part = if desc.is_empty() {
                String::new()
            } else {
                format!(" — {desc}")
            };
            strings.insert(
                idx,
                format!(
                    "[{idx}] OK {path} [replace]: {detail} ({old_lines}L → {new_lines}L){extra}{desc_part}"
                ),
            );
        } else {
            fail_count += 1;
            let tag = fail_tag(res.get("errorKind").and_then(Value::as_str));
            let err = res.get("error").and_then(Value::as_str).unwrap_or("");
            strings.insert(idx, format!("[{idx}] FAIL {rp} [replace]{tag}: {err}"));
        }
    }

    for (k, v) in warnings {
        if let (Ok(idx), Some(w)) = (k.parse::<usize>(), v.as_str()) {
            if let Some(line) = strings.get_mut(&idx) {
                line.push(' ');
                line.push_str(w);
            }
        }
    }

    let lines: Vec<String> = (1..=total)
        .filter_map(|i| strings.get(&i).cloned())
        .collect();
    let mut header = format!("Applied {ok_count}/{total} edits");
    if fail_count > 0 {
        header.push_str(&format!(" ({fail_count} failed)"));
    }
    if rejected {
        header.push_str(&format!(
            "; atomic preflight failed; no files written; {skipped_count} skipped"
        ));
    }
    if partial_count > 0 {
        header = header.replacen("Applied ", "Completed ", 1);
        header.push_str(&format!(
            "; {partial_count} edits were applied without confirmed undo"
        ));
    }
    format!("{header}\n{}", lines.join("\n"))
}

// ═══════════════════════════════════════════════════════════════════════════
//  tools.py
// ═══════════════════════════════════════════════════════════════════════════

pub fn tl_create_directory(abs_parent: &str, name: &str, is_forbidden: bool) -> Value {
    if abs_parent.is_empty() {
        return json!({"error": "No parent directory provided"});
    }
    let parent_p = Path::new(abs_parent);
    if !parent_p.is_dir() {
        return json!({"error": format!("Not a directory: {abs_parent}")});
    }
    let clean = name.trim();
    if clean.is_empty()
        || clean == "."
        || clean == ".."
        || clean.contains('/')
        || clean.contains('\\')
    {
        return json!({"error": "Invalid folder name — use a single name without slashes"});
    }
    let abs_p = parent_p.join(clean);
    if abs_p.parent() != Some(parent_p) {
        return json!({"error": "Invalid folder name"});
    }
    let abs_path = abs_p.to_string_lossy().into_owned();
    if is_forbidden {
        return json!({"error": format!("Refusing to create a folder at a system path: {abs_path}")});
    }
    if abs_p.exists() || abs_p.symlink_metadata().is_ok() {
        return json!({"error": format!("Already exists: {clean}")});
    }
    match fs::create_dir(&abs_p) {
        Ok(()) => json!({"ok": true, "path": abs_path, "name": clean, "parent": abs_parent}),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            json!({"error": format!("Permission denied: {abs_parent}"), "perm": true})
        }
        Err(e) => json!({"error": format!("Cannot create folder: {e}")}),
    }
}

pub fn tl_delete_directory(
    abs_path: &str,
    is_forbidden: bool,
    active_roots: &[String],
    trash_dir: &str,
    now_ms: i64,
) -> Value {
    if abs_path.is_empty() {
        return json!({"error": "No path provided"});
    }
    let p = Path::new(abs_path);
    if !p.is_dir() {
        return json!({"error": format!("Not a directory: {abs_path}")});
    }
    if p.symlink_metadata()
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
    {
        return json!({"error": "Refusing to delete a symlink"});
    }
    if is_forbidden {
        return json!({"error": format!("Refusing to delete a system path: {abs_path}")});
    }
    let real_self = fs::canonicalize(p)
        .map(|x| x.to_string_lossy().into_owned())
        .unwrap_or_else(|_| abs_path.to_string());
    if active_roots.iter().any(|r| r == &real_self) {
        return json!({"error": "This folder is an active workspace root — remove it from the workspace before deleting."});
    }
    let parent = p
        .parent()
        .map(|d| d.to_string_lossy().into_owned())
        .unwrap_or_else(|| "/".to_string());
    let base = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let dest_dir = Path::new(&parent).join(trash_dir).join(now_ms.to_string());
    let dest = dest_dir.join(base);
    if let Err(e) = fs::create_dir_all(&dest_dir) {
        return if e.kind() == std::io::ErrorKind::PermissionDenied {
            json!({"error": format!("Permission denied: {abs_path}"), "perm": true})
        } else {
            json!({"error": format!("Cannot delete folder: {e}")})
        };
    }
    match fs::rename(p, &dest) {
        Ok(()) => json!({
            "ok": true,
            "path": abs_path,
            "trashed": dest.to_string_lossy().into_owned(),
            "parent": parent,
        }),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            json!({"error": format!("Permission denied: {abs_path}"), "perm": true})
        }
        Err(_) => {
            // Cross-device fallback is handled by Python shutil.move.
            json!({
                "needs_move": true,
                "dest": dest.to_string_lossy().into_owned(),
                "parent": parent,
            })
        }
    }
}

pub fn tl_edits_not_array_msg(tool_name: &str, is_str: bool, shape: &str) -> String {
    if is_str {
        format!(
            "{tool_name}: \"edits\" arrived as a string, not an array. Send it as a real JSON array of objects (each {shape}) — do NOT stringify the array into one blob, and make sure inner quotes are escaped."
        )
    } else {
        format!("{tool_name}: \"edits\" array is required (each entry {shape}).")
    }
}

pub fn tl_prepare_read_files_args(fn_args: &Value) -> Value {
    let Some(obj) = fn_args.as_object() else {
        return json!({"kind": "not_list", "type_name": "NoneType"});
    };
    let mut wrapped_flat = false;
    let mut flat_path_preview = String::new();
    let reads_val = match obj.get("reads") {
        None | Some(Value::Null) => {
            let mut spec = Map::new();
            for key in ["path", "start_line", "end_line"] {
                if let Some(v) = obj.get(key) {
                    spec.insert(key.to_string(), v.clone());
                }
            }
            if let Some(pv) = spec.get("path") {
                wrapped_flat = true;
                let s = match pv {
                    Value::String(st) => st.clone(),
                    other => other.to_string(),
                };
                flat_path_preview = s.chars().take(120).collect();
                Value::Array(vec![Value::Object(spec)])
            } else {
                Value::Array(Vec::new())
            }
        }
        Some(v) => v.clone(),
    };

    let Some(arr) = reads_val.as_array() else {
        let type_name = match &reads_val {
            Value::String(_) => "str",
            Value::Bool(_) => "bool",
            Value::Number(n) if n.is_i64() || n.is_u64() => "int",
            Value::Number(_) => "float",
            Value::Object(_) => "dict",
            _ => "object",
        };
        return json!({
            "kind": "not_list",
            "error": format!(
                "Error: read_files expects \"reads\" to be an array of {{\"path\": \"...\", \"start_line\"?: int, \"end_line\"?: int}} objects. Got type={type_name}. Correct usage: {{\"reads\": [{{\"path\": \"file.py\"}}]}}"
            ),
        });
    };

    let mut expanded: Vec<Value> = Vec::with_capacity(arr.len());
    let mut recovered_counts: Vec<usize> = Vec::new();
    for spec in arr {
        let p_opt = match spec {
            Value::Object(m) => m.get("path").and_then(Value::as_str),
            Value::String(s) => Some(s.as_str()),
            _ => None,
        };
        let mut parsed_vec: Option<Vec<Value>> = None;
        if let Some(p) = p_opt {
            let trimmed = p.trim_start();
            if trimmed.starts_with('[') || trimmed.starts_with('{') {
                if let Ok(parsed) = serde_json::from_str::<Value>(p) {
                    match parsed {
                        Value::Object(_) => parsed_vec = Some(vec![parsed]),
                        Value::Array(v) if !v.is_empty() => parsed_vec = Some(v),
                        _ => {}
                    }
                }
            }
        }
        if let Some(v) = parsed_vec {
            recovered_counts.push(v.len());
            expanded.extend(v);
        } else {
            expanded.push(spec.clone());
        }
    }

    json!({
        "kind": "ok",
        "reads": expanded,
        "wrapped_flat": wrapped_flat,
        "flat_path_preview": flat_path_preview,
        "recovered_counts": recovered_counts,
    })
}

pub fn tl_format_write_file_result(result: &Value, conv_roots: &Map<String, Value>) -> String {
    let ok = result.get("ok").and_then(Value::as_bool).unwrap_or(false);
    if !ok {
        let err = result.get("error").and_then(Value::as_str).unwrap_or("");
        return format!("Write failed: {err}");
    }
    let created = result
        .get("created")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let path = result.get("path").and_then(Value::as_str).unwrap_or("");
    let lines = result.get("lines").and_then(Value::as_i64).unwrap_or(0);
    let bytes = result
        .get("bytesWritten")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let mut msg = format!(
        "File {}: {path} ({lines} lines, {})",
        if created { "created" } else { "updated" },
        fmt_size(bytes)
    );
    if let Some(abs) = result.get("absolutePath").and_then(Value::as_str) {
        if !abs.is_empty() {
            let abs_p = Path::new(abs);
            let mut best: Option<(&str, usize)> = None;
            for (name, state) in conv_roots {
                if let Some(rp) = state.get("path").and_then(Value::as_str) {
                    let rp_p = Path::new(rp);
                    if is_path_within(rp_p, abs_p) && best.is_none_or(|(_, len)| rp.len() > len) {
                        best = Some((name.as_str(), rp.len()));
                    }
                }
            }
            let label = best.map(|(n, _)| n).unwrap_or("(unregistered)");
            // Match Python `{absolute!r}` (single-quoted unless it contains single quotes).
            let repr_abs = if abs.contains('\'') && !abs.contains('"') {
                format!("\"{abs}\"")
            } else {
                format!("'{}'", abs.replace('\\', "\\\\").replace('\'', "\\'"))
            };
            msg.push_str(&format!(
                "\nResolved file: {repr_abs}; workspace root: {label}."
            ));
        }
    }
    if result
        .get("appended")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        let ab = result
            .get("appendedBytes")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        msg.push_str(&format!(" [appended {}]", fmt_size(ab)));
    }
    if let Some(w) = result.get("syntaxWarning").and_then(Value::as_str) {
        if !w.is_empty() {
            msg.push(' ');
            msg.push_str(w);
        }
    }
    msg
}

pub fn tl_format_apply_diff_result(result: &Value) -> String {
    let ok = result.get("ok").and_then(Value::as_bool).unwrap_or(false);
    if !ok {
        let tag = fail_tag(result.get("errorKind").and_then(Value::as_str));
        let err = result.get("error").and_then(Value::as_str).unwrap_or("");
        return format!("Diff failed{tag}: {err}");
    }
    let path = result.get("path").and_then(Value::as_str).unwrap_or("");
    let lc = result
        .get("linesChanged")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let ol = result.get("oldLines").and_then(Value::as_i64).unwrap_or(0);
    let nl = result.get("newLines").and_then(Value::as_i64).unwrap_or(0);
    let mut msg = format!("Applied diff to {path}: {lc} lines changed ({ol}L → {nl}L)");
    if let Some(rc) = result.get("replacedCount").and_then(Value::as_i64) {
        if rc > 0 {
            msg.push_str(&format!(" [{rc} occurrences replaced]"));
        }
    }
    if let Some(w) = result.get("syntaxWarning").and_then(Value::as_str) {
        if !w.is_empty() {
            msg.push(' ');
            msg.push_str(w);
        }
    }
    msg
}

pub fn tl_fast_path_command_result(command: &str, output: &str) -> String {
    let text = output.trim();
    let exit_code = if text.starts_with("Not a directory:")
        || text.starts_with("Unable to list directory:")
        || text.starts_with("find: ")
    {
        1
    } else {
        0
    };
    let mut res = format!("$ {command}\n");
    if !text.is_empty() {
        res.push_str(text);
        res.push('\n');
    }
    res.push_str(&format!("\n[exit code: {exit_code}]"));
    res
}

pub fn tl_apply_find_tail(
    entries: &[String],
    exhausted: bool,
    tail: &[Value],
    cap: usize,
) -> Option<String> {
    let needs_full_walk = tail
        .first()
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(Value::as_str)
        .is_some_and(|op| op != "head");
    if needs_full_walk && exhausted {
        return None;
    }
    if tail.is_empty() {
        let mut lines: Vec<String> = entries.iter().take(cap).cloned().collect();
        if entries.len() > cap {
            lines.push(format!(
                "find: [results capped at {cap}; narrow the pattern or path]"
            ));
        } else if exhausted {
            lines.push(
                "find: [search stopped by the walk budget - results are partial; try a more specific path]"
                    .to_string(),
            );
        }
        return Some(lines.join("\n"));
    }
    let mut cur: Vec<String> = entries.to_vec();
    let mut count_mode = false;
    for op_val in tail {
        let Some(arr) = op_val.as_array() else {
            continue;
        };
        let Some(op) = arr.first().and_then(Value::as_str) else {
            continue;
        };
        match op {
            "head" => {
                let n = arr.get(1).and_then(Value::as_u64).unwrap_or(0) as usize;
                cur.truncate(n);
            }
            "sort" => cur.sort(),
            "wc" => count_mode = true,
            _ => {}
        }
    }
    if count_mode {
        Some(cur.len().to_string())
    } else {
        Some(cur.join("\n"))
    }
}

pub fn tl_readonly_refusal(
    verdict: &str,
    cwd: &str,
    directory: &str,
    writable_start: bool,
) -> Option<String> {
    match verdict {
        "pytest-unsafe" => {
            let alternative = if writable_start {
                format!("; or run it from the writable start directory '{cwd}'")
            } else {
                String::new()
            };
            Some(format!(
                "run_command refused: pytest may write cache and report files, so this form is not allowed in '{directory}', a READ-ONLY workspace root. Pass `-p no:cacheprovider`, keep `PYTHONDONTWRITEBYTECODE` unset or true, and remove report, coverage or snapshot-output options; bytecode writes are otherwise suppressed automatically{alternative}."
            ))
        }
        "writes" => {
            if writable_start {
                Some(format!(
                    "run_command refused: the command starts in the writable root '{cwd}', but its leading `cd` moves it to '{directory}', inside a READ-ONLY workspace root. Commands that could modify files are not allowed there. Run it without that `cd`, or use read-only commands only."
                ))
            } else {
                Some(format!(
                    "run_command refused: the command runs in '{directory}', inside a READ-ONLY workspace root. Commands that could modify files are not allowed there. Run it in a writable root, or use read-only commands only."
                ))
            }
        }
        _ => None,
    }
}

pub fn tl_insert_tracking_warning(result: &str, warn: &str) -> String {
    // Match `\n?\[exit code: -?\d+\]\s*$` from the right without regex overhead.
    let trimmed_end = result.trim_end_matches(|c: char| c.is_ascii_whitespace());
    if let Some(without_bracket) = trimmed_end.strip_suffix(']') {
        if let Some(pos) = without_bracket.rfind("[exit code: ") {
            let num_part = &without_bracket[pos + "[exit code: ".len()..];
            let valid_num = if let Some(rest) = num_part.strip_prefix('-') {
                !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit())
            } else {
                !num_part.is_empty() && num_part.bytes().all(|b| b.is_ascii_digit())
            };
            if valid_num {
                let start = if pos > 0 && result.as_bytes()[pos - 1] == b'\n' {
                    pos - 1
                } else {
                    pos
                };
                return format!("{}{warn}{}", &result[..start], &result[start..]);
            }
        }
    }
    format!("{result}{warn}")
}

pub fn tl_command_env_root(cwd: &str, candidates: &[String]) -> String {
    let current = fs::canonicalize(cwd).unwrap_or_else(|_| PathBuf::from(cwd));
    let mut best: Option<PathBuf> = None;
    for cand in candidates {
        let root = fs::canonicalize(cand).unwrap_or_else(|_| PathBuf::from(cand));
        if is_path_within(&root, &current)
            && best
                .as_ref()
                .is_none_or(|b| root.as_os_str().len() > b.as_os_str().len())
        {
            best = Some(root);
        }
    }
    best.unwrap_or(current).to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn salvage_stages_payload_and_formats_recovery_note() {
        let root = std::env::temp_dir().join(format!(
            "tofu-salvage-test-{}-{}",
            std::process::id(),
            std::thread::current().name().unwrap_or("t")
        ));
        let _ = fs::remove_dir_all(&root);
        let res = wt_salvage_failed_content(
            "payload\n",
            "src/x.py",
            root.to_str().unwrap(),
            1024,
            3600.0,
            10,
            false,
        );
        let staged = res["staged"].as_str().unwrap();
        assert!(staged.starts_with(root.to_str().unwrap()));
        assert_eq!(fs::read_to_string(staged).unwrap(), "payload\n");
        let note = res["note"].as_str().unwrap();
        assert!(note.starts_with(" Your content (8 bytes) was NOT lost"));
        assert!(note.contains(staged));
        assert!(note.contains("run_command(command=\"mv '"));
        let _ = fs::remove_dir_all(&root);
    }
}
