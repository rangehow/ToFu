//! Pure-Rust report-only post-edit checks for JSON/JSONC and C/C++ diagnostics
//! (`lib/project_mod/write_tools/_post_edit_checks.py`).

use regex::Regex;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;
use std::time::UNIX_EPOCH;

use crate::shlex_compat;

pub const CHECK_MAX_CHARS: usize = 2_000_000;
const STDERR_CLIP: usize = 16_000;
const CCDB_WALK_UP: usize = 8;
const CCDB_CACHE_MAX: usize = 8;

const INCONCLUSIVE_MSG: &[&str] = &[
    "file not found",
    "No such file or directory",
    "unrecognized command-line option",
    "unrecognized command line option",
    "unknown argument",
    "command-line option",
];

const ARG_DROP_EXACT: &[&str] = &[
    "-c",
    "-S",
    "-E",
    "-MD",
    "-MMD",
    "-MP",
    "-MG",
    "-fsyntax-only",
];
const ARG_DROP_VALUE: &[&str] = &["-o", "-MF", "-MT", "-MQ", "-x"];
const ARG_DROP_PREFIX: &[&str] = &["-o", "-MF", "-MT", "-MQ", "--output"];

fn diag_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?m)^(?P<file>[^\n:]+):(?P<line>\d+)(?::\d+)?:\s*(?P<sev>fatal error|error|warning|note):\s*(?P<msg>[^\n]*)$",
        )
        .expect("diag regex")
    })
}

pub fn blank_jsonc(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = chars.clone();
    let n = chars.len();
    let mut i = 0usize;
    let mut in_str = false;
    while i < n {
        let ch = chars[i];
        if in_str {
            if ch == '\\' {
                i += 2;
                continue;
            }
            if ch == '"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        if ch == '"' {
            in_str = true;
            i += 1;
            continue;
        }
        if ch == '/' && i + 1 < n && chars[i + 1] == '/' {
            let mut j = i;
            while j < n && chars[j] != '\n' {
                out[j] = ' ';
                j += 1;
            }
            i = j;
            continue;
        }
        if ch == '/' && i + 1 < n && chars[i + 1] == '*' {
            let mut j = i;
            while j + 1 < n && !(chars[j] == '*' && chars[j + 1] == '/') {
                if chars[j] != '\n' {
                    out[j] = ' ';
                }
                j += 1;
            }
            for k in j..(j + 2).min(n) {
                if chars[k] != '\n' {
                    out[k] = ' ';
                }
            }
            i = (j + 2).min(n);
            continue;
        }
        if ch == ',' {
            let mut j = i + 1;
            while j < n && matches!(chars[j], ' ' | '\t' | '\r' | '\n') {
                j += 1;
            }
            if j < n && matches!(chars[j], '}' | ']') {
                out[i] = ' ';
            }
            i += 1;
            continue;
        }
        i += 1;
    }
    out.into_iter().collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsonParseErr {
    pub lineno: usize,
    pub colno: usize,
    pub msg: String,
}

fn try_parse_json(text: &str) -> Result<(), JsonParseErr> {
    match serde_json::from_str::<Value>(text) {
        Ok(_) => Ok(()),
        Err(err) => {
            // Abstain on pathological recursion depth, matching Python's RecursionError abstinence.
            let msg = err.to_string();
            if msg.contains("recursion limit exceeded") {
                return Ok(());
            }
            Err(JsonParseErr {
                lineno: err.line(),
                colno: err.column(),
                msg,
            })
        }
    }
}

pub fn json_parses(text: &str) -> (bool, Option<JsonParseErr>) {
    let strict_err = match try_parse_json(text) {
        Ok(()) => return (true, None),
        Err(err) => err,
    };
    let cleaned = blank_jsonc(text);
    if cleaned == text {
        return (false, Some(strict_err));
    }
    match try_parse_json(&cleaned) {
        Ok(()) => (true, None),
        Err(err) => (false, Some(err)),
    }
}

pub fn json_check(rel_path: &str, before_text: Option<&str>, new_text: &str) -> String {
    if new_text.chars().count() > CHECK_MAX_CHARS {
        return String::new();
    }
    if let Some(before) = before_text {
        if before.chars().count() > CHECK_MAX_CHARS {
            return String::new();
        }
        let (pre_ok, _) = json_parses(before);
        if !pre_ok {
            return String::new();
        }
    }
    let (post_ok, err) = json_parses(new_text);
    if post_ok {
        return String::new();
    }
    let where_str = match err {
        Some(e) if e.lineno > 0 => format!("line {} column {}: {}", e.lineno, e.colno, e.msg),
        Some(e) => e.msg,
        None => "invalid JSON".to_owned(),
    };
    let lead = if before_text.is_none() {
        format!("{rel_path} was created with invalid JSON")
    } else {
        format!("this edit left {rel_path} invalid JSON (it parsed cleanly before)")
    };
    format!("JSON CHECK: {lead} — {where_str}. Fix it in a follow-up edit.")
}

pub fn c_language_for(rel_path: &str) -> Option<&'static str> {
    let ext = Path::new(rel_path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| format!(".{e}"))?;
    match ext.as_str() {
        ".c" => Some("c"),
        ".cc" | ".cpp" | ".cxx" | ".c++" | ".hpp" | ".hh" | ".hxx" | ".h++" => Some("c++"),
        _ => None,
    }
}

fn normpath_posix(path: &str) -> String {
    let is_abs = path.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for comp in Path::new(path).components() {
        match comp {
            Component::RootDir => {}
            Component::CurDir => {}
            Component::ParentDir => {
                if let Some(&last) = parts.last() {
                    if last != ".." {
                        parts.pop();
                        continue;
                    }
                }
                if !is_abs {
                    parts.push("..");
                }
            }
            Component::Normal(s) => {
                if let Some(st) = s.to_str() {
                    parts.push(st);
                }
            }
            Component::Prefix(p) => {
                if let Some(st) = p.as_os_str().to_str() {
                    parts.push(st);
                }
            }
        }
    }
    if is_abs {
        if parts.is_empty() {
            "/".to_owned()
        } else {
            format!("/{}", parts.join("/"))
        }
    } else if parts.is_empty() {
        ".".to_owned()
    } else {
        parts.join("/")
    }
}

fn join_and_norm(dir: &str, rel: &str) -> String {
    if Path::new(rel).is_absolute() || dir.is_empty() {
        normpath_posix(rel)
    } else {
        normpath_posix(&format!("{dir}/{rel}"))
    }
}

type CcdbFileMap = HashMap<String, (String, Vec<String>)>;

#[derive(Default)]
pub struct CcdbCache {
    order: Vec<String>,
    entries: HashMap<String, (u128, CcdbFileMap)>,
}

impl CcdbCache {
    pub fn load(&mut self, json_path: &str) -> Option<&CcdbFileMap> {
        let meta = fs::metadata(json_path).ok()?;
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        if let Some((cached_mtime, _)) = self.entries.get(json_path) {
            if *cached_mtime == mtime {
                return self.entries.get(json_path).map(|(_, m)| m);
            }
        }
        let mut mapping: HashMap<String, (String, Vec<String>)> = HashMap::new();
        if let Ok(raw) = fs::read_to_string(json_path) {
            if let Ok(Value::Array(entries)) = serde_json::from_str::<Value>(&raw) {
                let default_dir = Path::new(json_path)
                    .parent()
                    .and_then(|p| p.to_str())
                    .unwrap_or("")
                    .to_owned();
                for entry in entries {
                    let Some(obj) = entry.as_object() else {
                        continue;
                    };
                    let directory = obj
                        .get("directory")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .unwrap_or_else(|| default_dir.clone());
                    let Some(src) = obj
                        .get("file")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    else {
                        continue;
                    };
                    let args_opt: Option<Vec<String>> =
                        if let Some(arr) = obj.get("arguments").and_then(Value::as_array) {
                            Some(
                                arr.iter()
                                    .map(|v| match v {
                                        Value::String(s) => s.clone(),
                                        other => other.to_string(),
                                    })
                                    .collect(),
                            )
                        } else if let Some(cmd) = obj.get("command").and_then(Value::as_str) {
                            shlex_compat::shlex_split(cmd).ok()
                        } else {
                            None
                        };
                    let Some(args) = args_opt else {
                        continue;
                    };
                    if args.is_empty() {
                        continue;
                    }
                    let norm = join_and_norm(&directory, src);
                    mapping.insert(norm, (directory, args));
                }
            }
        }
        if !self.entries.contains_key(json_path) {
            if self.entries.len() >= CCDB_CACHE_MAX {
                if let Some(oldest) = self.order.first().cloned() {
                    self.order.remove(0);
                    self.entries.remove(&oldest);
                }
            }
            self.order.push(json_path.to_owned());
        }
        self.entries.insert(json_path.to_owned(), (mtime, mapping));
        self.entries.get(json_path).map(|(_, m)| m)
    }

    pub fn entry(&mut self, abs_path: &str) -> Option<(String, Vec<String>, String)> {
        let abs = if Path::new(abs_path).is_absolute() {
            PathBuf::from(abs_path)
        } else {
            std::env::current_dir()
                .unwrap_or_else(|_| PathBuf::from("."))
                .join(abs_path)
        };
        let mut here = abs
            .parent()
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/"));
        let target = normpath_posix(abs_path);
        for _ in 0..CCDB_WALK_UP {
            let candidates = [
                here.join("compile_commands.json"),
                here.join("build").join("compile_commands.json"),
            ];
            for cand in candidates {
                let cand_str = cand.to_string_lossy().into_owned();
                if let Some(mapping) = self.load(&cand_str) {
                    if let Some((dir, args)) = mapping.get(&target) {
                        return Some((dir.clone(), args.clone(), target));
                    }
                }
            }
            let Some(parent) = here.parent() else {
                break;
            };
            if parent == here {
                break;
            }
            here = parent.to_path_buf();
        }
        None
    }

    pub fn clear(&mut self) {
        self.order.clear();
        self.entries.clear();
    }
}

pub fn sanitize_db_args(
    args: &[String],
    directory: &str,
    src_abs_norm: &str,
) -> Option<Vec<String>> {
    if args.iter().any(|a| a.starts_with('@')) {
        return None;
    }
    let mut out = Vec::new();
    let mut i = 1usize;
    while i < args.len() {
        let arg = &args[i];
        if ARG_DROP_VALUE.contains(&arg.as_str()) {
            i += 2;
            continue;
        }
        if ARG_DROP_EXACT.contains(&arg.as_str())
            || ARG_DROP_PREFIX
                .iter()
                .any(|p| arg.starts_with(p) && arg.len() > p.len())
        {
            i += 1;
            continue;
        }
        if arg == "-" {
            i += 1;
            continue;
        }
        if !arg.starts_with('-') && join_and_norm(directory, arg) == src_abs_norm {
            i += 1;
            continue;
        }
        out.push(arg.clone());
        i += 1;
    }
    Some(out)
}

pub fn classify_c_diagnostics(stderr: &str, returncode: i64) -> Option<Vec<(usize, String)>> {
    let clipped: String = stderr.chars().take(STDERR_CLIP).collect();
    if returncode == 0 {
        return Some(Vec::new());
    }
    if clipped.trim().is_empty() {
        return None;
    }
    for marker in INCONCLUSIVE_MSG {
        if clipped.contains(marker) {
            return None;
        }
    }
    let mut reportable = Vec::new();
    let mut saw_diag = false;
    for caps in diag_re().captures_iter(&clipped) {
        let sev = caps.name("sev").map(|m| m.as_str()).unwrap_or("");
        if sev != "fatal error" && sev != "error" {
            continue;
        }
        saw_diag = true;
        let msg = caps.name("msg").map(|m| m.as_str()).unwrap_or("").trim();
        if msg.starts_with("#error") {
            return None;
        }
        let file = caps.name("file").map(|m| m.as_str()).unwrap_or("");
        if file != "<stdin>" {
            continue;
        }
        let line: usize = caps
            .name("line")
            .and_then(|m| m.as_str().parse().ok())
            .unwrap_or(0);
        reportable.push((line, msg.to_owned()));
        if reportable.len() >= 5 {
            break;
        }
    }
    if !reportable.is_empty() {
        return Some(reportable);
    }
    if saw_diag {
        Some(Vec::new())
    } else {
        None
    }
}

pub fn format_c_warning(
    rel_path: &str,
    compiler: &str,
    diags: &[(usize, String)],
    is_new: bool,
) -> String {
    let Some((first_line, raw_msg)) = diags.first() else {
        return String::new();
    };
    let first_msg = if raw_msg.chars().count() > 160 {
        let prefix: String = raw_msg.chars().take(159).collect();
        format!("{prefix}…")
    } else {
        raw_msg.clone()
    };
    let more = if diags.len() > 1 {
        format!(" (+{} more errors)", diags.len() - 1)
    } else {
        String::new()
    };
    let base_compiler = Path::new(compiler)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(compiler);
    let tool = format!("{base_compiler} -fsyntax-only");
    let lead = if is_new {
        format!("{rel_path} was created with code that fails `{tool}`")
    } else {
        format!("this edit left {rel_path} failing `{tool}` (it passed before)")
    };
    format!(
        "COMPILE CHECK: {lead} — line {first_line}: {first_msg}{more}. Fix it in a follow-up edit (verify with run_command on the project)."
    )
}

pub fn json_parses_to_value(text: &str) -> Value {
    let (ok, err) = json_parses(text);
    match err {
        None => json!({"ok": ok, "error": null}),
        Some(e) => json!({
            "ok": ok,
            "error": {
                "lineno": e.lineno,
                "colno": e.colno,
                "msg": e.msg,
            }
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jsonc_and_diagnostics() {
        let text = "{\n  // note\n  \"a\": 1, /* inline */ \"b\": 2,\n}";
        assert!(json_parses(text).0);
        let bad = "{\n/* multi\nline */\n\"x\": 1 oops\n}";
        let (ok, err) = json_parses(bad);
        assert!(!ok);
        assert_eq!(err.unwrap().lineno, 4);

        let diags = classify_c_diagnostics(
            "<stdin>:3:5: error: expected ';' after expression\nhdr.h:9:1: error: unknown\n",
            1,
        );
        assert_eq!(
            diags,
            Some(vec![(3, "expected ';' after expression".to_owned())])
        );
    }
}
