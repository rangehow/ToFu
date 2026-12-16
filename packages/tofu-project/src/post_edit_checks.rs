//! Pure-Rust report-only post-edit checks for JSON/JSONC, TOML, YAML, and C/C++
//! diagnostics (`packages/tofu-project/src`).

use regex::Regex;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, OnceLock};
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

// ── Shared Parse Error & Global C/C++ Compile-Commands Helper ────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseErr {
    pub lineno: usize,
    pub colno: usize,
    pub msg: String,
}

fn line_col_at(src: &str, byte_pos: usize) -> (usize, usize) {
    let clamped = byte_pos.min(src.len());
    let mut line = 1usize;
    let mut line_start = 0usize;
    for (idx, b) in src.as_bytes()[..clamped].iter().enumerate() {
        if *b == b'\n' {
            line += 1;
            line_start = idx + 1;
        }
    }
    let col = src[line_start..clamped].chars().count() + 1;
    (line, col)
}

fn global_ccdb_cache() -> &'static Mutex<CcdbCache> {
    static CACHE: OnceLock<Mutex<CcdbCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(CcdbCache::default()))
}

/// Process-global cached lookup into the nearest `compile_commands.json`
/// (reloaded automatically whenever `compile_commands.json`'s mtime changes).
pub fn ccdb_lookup(abs_path: &str) -> Option<(String, Vec<String>, String)> {
    let mut cache = global_ccdb_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(hit) = cache.entry(abs_path) {
        return Some(hit);
    }
    if let Ok(canon) = fs::canonicalize(abs_path) {
        let canon_str = canon.to_string_lossy();
        if canon_str != abs_path {
            return cache.entry(&canon_str);
        }
    }
    None
}

/// Clear the process-global `CcdbCache` (primarily for isolated tests).
pub fn clear_ccdb_cache() {
    let mut cache = global_ccdb_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    cache.clear();
}

/// Prepared `-fsyntax-only` invocation for piping a C/C++ source file via stdin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CCheckCommand {
    /// Preferred compiler executable (from `compile_commands.json` or default `"clang"`/`"clang++"`).
    pub compiler: String,
    /// Fallback compiler executables to try if `compiler` is not found on PATH.
    pub fallback_compilers: Vec<&'static str>,
    /// Language flag passed to `-x` (`"c"` or `"c++"`).
    pub lang: &'static str,
    /// Working directory for resolving relative `-I` flags.
    pub cwd: PathBuf,
    /// Full argument list ending with `"-"` (reads source from stdin so `classify_c_diagnostics`
    /// matches `<stdin>:` lines accurately).
    pub args: Vec<String>,
    /// Whether this command came from a `compile_commands.json` entry.
    pub from_ccdb: bool,
}

fn is_compiler_wrapper(arg0: &str) -> bool {
    let base = Path::new(arg0)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(arg0)
        .to_ascii_lowercase();
    matches!(
        base.as_str(),
        "ccache" | "sccache" | "distcc" | "icecc" | "env"
    )
}

/// Build a `-fsyntax-only` syntax-check command for a C/C++ source file, using
/// `CcdbCache` + `compile_commands.json` when available and falling back to
/// standalone `-I <parent> -I <workspace>` flags otherwise.
pub fn build_c_syntax_check_command(abs_path: &Path, workspace: &Path) -> Option<CCheckCommand> {
    let abs_str = abs_path.to_string_lossy();
    let lang = c_language_for(&abs_str)?;
    let fallback_compilers: Vec<&'static str> = if lang == "c++" {
        vec!["clang++", "g++"]
    } else {
        vec!["clang", "gcc"]
    };

    if let Some((dir, raw_args, src_abs_norm)) = ccdb_lookup(&abs_str) {
        let mut slice_start = 0usize;
        while slice_start + 1 < raw_args.len() && is_compiler_wrapper(&raw_args[slice_start]) {
            slice_start += 1;
        }
        let effective = &raw_args[slice_start..];
        if let Some(compiler) = effective.first().filter(|s| !s.is_empty()) {
            if let Some(sanitized) = sanitize_db_args(effective, &dir, &src_abs_norm) {
                let mut args = Vec::with_capacity(sanitized.len() + 4);
                args.push("-x".to_owned());
                args.push(lang.to_owned());
                args.push("-fsyntax-only".to_owned());
                args.extend(sanitized);
                args.push("-".to_owned());
                let cwd = if Path::new(&dir).is_dir() {
                    PathBuf::from(&dir)
                } else {
                    workspace.to_path_buf()
                };
                return Some(CCheckCommand {
                    compiler: compiler.clone(),
                    fallback_compilers,
                    lang,
                    cwd,
                    args,
                    from_ccdb: true,
                });
            }
        }
    }

    let mut args = vec!["-x".to_owned(), lang.to_owned(), "-fsyntax-only".to_owned()];
    if let Some(parent) = abs_path.parent() {
        args.push("-I".to_owned());
        args.push(parent.to_string_lossy().into_owned());
    }
    args.push("-I".to_owned());
    args.push(workspace.to_string_lossy().into_owned());
    args.push("-".to_owned());

    Some(CCheckCommand {
        compiler: fallback_compilers[0].to_owned(),
        fallback_compilers,
        lang,
        cwd: workspace.to_path_buf(),
        args,
        from_ccdb: false,
    })
}

// ── Pure-Rust TOML 1.0 Syntax Validator ──────────────────────────────────────

enum TomlNode {
    Value,
    Table {
        explicit: bool,
        inline: bool,
        entries: HashMap<String, TomlNode>,
    },
    ArrayOfTables(Vec<HashMap<String, TomlNode>>),
}

enum TomlStep {
    Key(String),
    Index(usize),
}

struct TomlValidator<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> TomlValidator<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src,
            bytes: src.as_bytes(),
            pos: 0,
        }
    }

    fn err(&self, byte_pos: usize, msg: impl Into<String>) -> ParseErr {
        let (lineno, colno) = line_col_at(self.src, byte_pos);
        ParseErr {
            lineno,
            colno,
            msg: msg.into(),
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn starts_with(&self, needle: &str) -> bool {
        self.src[self.pos..].starts_with(needle)
    }

    fn skip_ws(&mut self) {
        while let Some(b' ' | b'\t') = self.peek() {
            self.pos += 1;
        }
    }

    fn skip_ws_comments_newlines(&mut self) {
        loop {
            match self.peek() {
                Some(b' ' | b'\t' | b'\r' | b'\n') => self.pos += 1,
                Some(b'#') => {
                    while let Some(b) = self.peek() {
                        self.pos += 1;
                        if b == b'\n' {
                            break;
                        }
                    }
                }
                _ => break,
            }
        }
    }

    fn skip_line_tail(&mut self) -> Result<(), ParseErr> {
        self.skip_ws();
        match self.peek() {
            None => Ok(()),
            Some(b'#') => {
                while let Some(b) = self.peek() {
                    self.pos += 1;
                    if b == b'\n' {
                        break;
                    }
                }
                Ok(())
            }
            Some(b'\n') => {
                self.pos += 1;
                Ok(())
            }
            Some(b'\r') => {
                self.pos += 1;
                if self.peek() == Some(b'\n') {
                    self.pos += 1;
                }
                Ok(())
            }
            Some(other) => Err(self.err(
                self.pos,
                format!("unexpected trailing character '{}'", other as char),
            )),
        }
    }

    fn parse_document(&mut self) -> Result<(), ParseErr> {
        let mut root = TomlNode::Table {
            explicit: true,
            inline: false,
            entries: HashMap::new(),
        };
        let mut current_path: Vec<TomlStep> = Vec::new();
        loop {
            self.skip_ws_comments_newlines();
            let Some(b) = self.peek() else {
                break;
            };
            let stmt_pos = self.pos;
            if b == b'[' {
                if self.starts_with("[[") {
                    self.pos += 2;
                    let keys = self.parse_key_path()?;
                    self.skip_ws();
                    if !self.starts_with("]]") {
                        return Err(self.err(self.pos, "expected ']]' to close array table header"));
                    }
                    self.pos += 2;
                    self.skip_line_tail()?;
                    current_path = toml_ensure_array_table(&mut root, &keys)
                        .map_err(|m| self.err(stmt_pos, m))?;
                } else {
                    self.pos += 1;
                    let keys = self.parse_key_path()?;
                    self.skip_ws();
                    if self.peek() != Some(b']') {
                        return Err(self.err(self.pos, "expected ']' to close table header"));
                    }
                    self.pos += 1;
                    self.skip_line_tail()?;
                    current_path =
                        toml_ensure_table(&mut root, &keys).map_err(|m| self.err(stmt_pos, m))?;
                }
            } else {
                let keys = self.parse_key_path()?;
                self.skip_ws();
                if self.peek() != Some(b'=') {
                    return Err(self.err(self.pos, "expected '=' after key"));
                }
                self.pos += 1;
                self.skip_ws();
                let val_node = self.parse_value()?;
                self.skip_line_tail()?;
                let target = toml_resolve_mut(&mut root, &current_path)
                    .map_err(|m| self.err(stmt_pos, m))?;
                toml_insert_dotted_map(target, &keys, val_node)
                    .map_err(|m| self.err(stmt_pos, m))?;
            }
        }
        Ok(())
    }

    fn parse_key_path(&mut self) -> Result<Vec<String>, ParseErr> {
        let mut keys = Vec::new();
        loop {
            self.skip_ws();
            keys.push(self.parse_single_key()?);
            self.skip_ws();
            if self.peek() == Some(b'.') {
                self.pos += 1;
            } else {
                break;
            }
        }
        Ok(keys)
    }

    fn parse_single_key(&mut self) -> Result<String, ParseErr> {
        match self.peek() {
            Some(b'"') => self.parse_basic_string(),
            Some(b'\'') => self.parse_literal_string(),
            Some(_) => {
                let start = self.pos;
                while let Some(b) = self.peek() {
                    if b.is_ascii_alphanumeric() || b == b'_' || b == b'-' {
                        self.pos += 1;
                    } else {
                        break;
                    }
                }
                if self.pos == start {
                    return Err(self.err(self.pos, "expected TOML key"));
                }
                Ok(self.src[start..self.pos].to_owned())
            }
            None => Err(self.err(self.pos, "unexpected end of input while parsing key")),
        }
    }

    fn parse_value(&mut self) -> Result<TomlNode, ParseErr> {
        self.skip_ws();
        match self.peek() {
            Some(b'"') => {
                if self.starts_with("\"\"\"") {
                    self.parse_multiline_basic_string()?;
                } else {
                    self.parse_basic_string()?;
                }
                Ok(TomlNode::Value)
            }
            Some(b'\'') => {
                if self.starts_with("'''") {
                    self.parse_multiline_literal_string()?;
                } else {
                    self.parse_literal_string()?;
                }
                Ok(TomlNode::Value)
            }
            Some(b'[') => {
                self.parse_array()?;
                Ok(TomlNode::Value)
            }
            Some(b'{') => self.parse_inline_table(),
            Some(_) => {
                self.parse_scalar()?;
                Ok(TomlNode::Value)
            }
            None => Err(self.err(self.pos, "expected value before end of input")),
        }
    }

    fn parse_basic_string(&mut self) -> Result<String, ParseErr> {
        let start = self.pos;
        if self.peek() != Some(b'"') {
            return Err(self.err(self.pos, "expected '\"'"));
        }
        self.pos += 1;
        let mut out = String::new();
        while let Some(b) = self.peek() {
            match b {
                b'"' => {
                    self.pos += 1;
                    return Ok(out);
                }
                b'\\' => {
                    self.pos += 1;
                    out.push(self.parse_escape()?);
                }
                b'\n' | b'\r' => {
                    return Err(self.err(self.pos, "unterminated basic string"));
                }
                c if c < 0x20 && c != b'\t' => {
                    return Err(self.err(self.pos, "unescaped control character in string"));
                }
                _ => out.push(self.next_char()?),
            }
        }
        Err(self.err(start, "unterminated basic string"))
    }

    fn parse_multiline_basic_string(&mut self) -> Result<(), ParseErr> {
        let start = self.pos;
        self.pos += 3;
        if self.peek() == Some(b'\r') {
            self.pos += 1;
        }
        if self.peek() == Some(b'\n') {
            self.pos += 1;
        }
        while self.pos < self.bytes.len() {
            if self.starts_with("\"\"\"") {
                let mut quotes = 0usize;
                while self.peek() == Some(b'"') {
                    self.pos += 1;
                    quotes += 1;
                }
                if quotes > 5 {
                    return Err(self.err(self.pos, "too many quotes in multiline string"));
                }
                return Ok(());
            }
            if self.peek() == Some(b'\\') {
                self.pos += 1;
                let saved = self.pos;
                while let Some(b' ' | b'\t') = self.peek() {
                    self.pos += 1;
                }
                if matches!(self.peek(), Some(b'\n' | b'\r')) {
                    while matches!(self.peek(), Some(b' ' | b'\t' | b'\r' | b'\n')) {
                        self.pos += 1;
                    }
                    continue;
                }
                self.pos = saved;
                self.parse_escape()?;
            } else {
                let b = self.bytes[self.pos];
                if b < 0x20 && !matches!(b, b'\t' | b'\n' | b'\r') {
                    return Err(
                        self.err(self.pos, "unescaped control character in multiline string")
                    );
                }
                self.next_char()?;
            }
        }
        Err(self.err(start, "unterminated multiline basic string"))
    }

    fn parse_literal_string(&mut self) -> Result<String, ParseErr> {
        let start = self.pos;
        if self.peek() != Some(b'\'') {
            return Err(self.err(self.pos, "expected '\\''"));
        }
        self.pos += 1;
        let content_start = self.pos;
        while let Some(b) = self.peek() {
            if b == b'\'' {
                let text = self.src[content_start..self.pos].to_owned();
                self.pos += 1;
                return Ok(text);
            }
            if b == b'\n' || b == b'\r' {
                return Err(self.err(self.pos, "unterminated literal string"));
            }
            if b < 0x20 && b != b'\t' {
                return Err(self.err(self.pos, "unescaped control character in literal string"));
            }
            self.pos += 1;
        }
        Err(self.err(start, "unterminated literal string"))
    }

    fn parse_multiline_literal_string(&mut self) -> Result<(), ParseErr> {
        let start = self.pos;
        self.pos += 3;
        if self.peek() == Some(b'\r') {
            self.pos += 1;
        }
        if self.peek() == Some(b'\n') {
            self.pos += 1;
        }
        while self.pos < self.bytes.len() {
            if self.starts_with("'''") {
                let mut quotes = 0usize;
                while self.peek() == Some(b'\'') {
                    self.pos += 1;
                    quotes += 1;
                }
                if quotes > 5 {
                    return Err(self.err(self.pos, "too many quotes in multiline literal string"));
                }
                return Ok(());
            }
            let b = self.bytes[self.pos];
            if b < 0x20 && !matches!(b, b'\t' | b'\n' | b'\r') {
                return Err(self.err(
                    self.pos,
                    "unescaped control character in multiline literal string",
                ));
            }
            self.next_char()?;
        }
        Err(self.err(start, "unterminated multiline literal string"))
    }

    fn parse_escape(&mut self) -> Result<char, ParseErr> {
        let esc_pos = self.pos;
        let Some(b) = self.peek() else {
            return Err(self.err(esc_pos, "unexpected end of input in escape sequence"));
        };
        self.pos += 1;
        match b {
            b'b' => Ok('\u{08}'),
            b't' => Ok('\t'),
            b'n' => Ok('\n'),
            b'f' => Ok('\u{0c}'),
            b'r' => Ok('\r'),
            b'"' => Ok('"'),
            b'\\' => Ok('\\'),
            b'u' => self.parse_unicode_escape(4),
            b'U' => self.parse_unicode_escape(8),
            other => Err(self.err(
                esc_pos,
                format!("invalid escape sequence '\\{}'", other as char),
            )),
        }
    }

    fn parse_unicode_escape(&mut self, len: usize) -> Result<char, ParseErr> {
        let esc_pos = self.pos;
        if self.pos + len > self.bytes.len() {
            return Err(self.err(esc_pos, "truncated unicode escape"));
        }
        let hex = &self.src[self.pos..self.pos + len];
        if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(self.err(esc_pos, format!("invalid unicode escape '{hex}'")));
        }
        self.pos += len;
        let code = u32::from_str_radix(hex, 16)
            .map_err(|_| self.err(esc_pos, format!("invalid unicode escape '{hex}'")))?;
        char::from_u32(code)
            .ok_or_else(|| self.err(esc_pos, format!("invalid unicode scalar {code:#x}")))
    }

    fn next_char(&mut self) -> Result<char, ParseErr> {
        let ch = self.src[self.pos..]
            .chars()
            .next()
            .ok_or_else(|| self.err(self.pos, "unexpected end of input"))?;
        self.pos += ch.len_utf8();
        Ok(ch)
    }

    fn parse_array(&mut self) -> Result<(), ParseErr> {
        let start = self.pos;
        self.pos += 1; // '['
        loop {
            self.skip_ws_comments_newlines();
            if self.peek() == Some(b']') {
                self.pos += 1;
                return Ok(());
            }
            if self.peek().is_none() {
                return Err(self.err(start, "unterminated array '['"));
            }
            self.parse_value()?;
            self.skip_ws_comments_newlines();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(());
                }
                _ => return Err(self.err(self.pos, "expected ',' or ']' in array")),
            }
        }
    }

    fn parse_inline_table(&mut self) -> Result<TomlNode, ParseErr> {
        let start = self.pos;
        self.pos += 1; // '{'
        let mut table = TomlNode::Table {
            explicit: true,
            inline: true,
            entries: HashMap::new(),
        };
        loop {
            self.skip_ws_comments_newlines();
            if self.peek() == Some(b'}') {
                self.pos += 1;
                return Ok(table);
            }
            if self.peek().is_none() {
                return Err(self.err(start, "unterminated inline table '{'"));
            }
            let key_pos = self.pos;
            let keys = self.parse_key_path()?;
            self.skip_ws();
            if self.peek() != Some(b'=') {
                return Err(self.err(self.pos, "expected '=' in inline table"));
            }
            self.pos += 1;
            self.skip_ws();
            let value = self.parse_value()?;
            toml_insert_dotted(&mut table, &keys, value).map_err(|m| self.err(key_pos, m))?;
            self.skip_ws_comments_newlines();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(table);
                }
                _ => return Err(self.err(self.pos, "expected ',' or '}' in inline table")),
            }
        }
    }

    fn parse_scalar(&mut self) -> Result<(), ParseErr> {
        let start = self.pos;
        while let Some(b) = self.peek() {
            if matches!(b, b',' | b']' | b'}' | b'#' | b'\n' | b'\r') {
                break;
            }
            self.pos += 1;
        }
        let token = self.src[start..self.pos].trim();
        if token.is_empty() {
            return Err(self.err(start, "expected value"));
        }
        if is_valid_toml_scalar(token) {
            Ok(())
        } else {
            Err(self.err(start, format!("invalid TOML value {token:?}")))
        }
    }
}

fn valid_underscore_digits(s: &str, radix: u32) -> bool {
    if s.is_empty() || s.starts_with('_') || s.ends_with('_') || s.contains("__") {
        return false;
    }
    s.chars().all(|c| c == '_' || c.is_digit(radix))
}

fn is_valid_toml_int(token: &str) -> bool {
    if let Some(hex) = token.strip_prefix("0x") {
        return valid_underscore_digits(hex, 16);
    }
    if let Some(oct) = token.strip_prefix("0o") {
        return valid_underscore_digits(oct, 8);
    }
    if let Some(bin) = token.strip_prefix("0b") {
        return valid_underscore_digits(bin, 2);
    }
    let body = token
        .strip_prefix('+')
        .or_else(|| token.strip_prefix('-'))
        .unwrap_or(token);
    if !valid_underscore_digits(body, 10) {
        return false;
    }
    // Leading zeros are forbidden in TOML decimal integers (except plain "0" / "+0" / "-0").
    if body.len() > 1 && body.starts_with('0') {
        return false;
    }
    body.replace('_', "").parse::<i128>().is_ok()
}

fn is_valid_toml_float(token: &str) -> bool {
    let body = token
        .strip_prefix('+')
        .or_else(|| token.strip_prefix('-'))
        .unwrap_or(token);
    if matches!(body, "inf" | "nan") {
        return true;
    }
    if !body.contains('.') && !body.contains('e') && !body.contains('E') {
        return false;
    }
    let (mantissa, exp_opt) = match body.find(['e', 'E']) {
        Some(idx) => (&body[..idx], Some(&body[idx + 1..])),
        None => (body, None),
    };
    if let Some(exp) = exp_opt {
        let exp_body = exp
            .strip_prefix('+')
            .or_else(|| exp.strip_prefix('-'))
            .unwrap_or(exp);
        if !valid_underscore_digits(exp_body, 10) {
            return false;
        }
    }
    if let Some((int_part, frac_part)) = mantissa.split_once('.') {
        if frac_part.contains('.') {
            return false;
        }
        if !valid_underscore_digits(int_part, 10) || !valid_underscore_digits(frac_part, 10) {
            return false;
        }
        if int_part.len() > 1 && int_part.starts_with('0') {
            return false;
        }
    } else {
        if !valid_underscore_digits(mantissa, 10) {
            return false;
        }
        if mantissa.len() > 1 && mantissa.starts_with('0') {
            return false;
        }
    }
    body.replace('_', "").parse::<f64>().is_ok()
}

fn is_ascii_digits(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| b.is_ascii_digit())
}

fn is_valid_toml_date(s: &str) -> bool {
    let parts: Vec<&str> = s.split('-').collect();
    if parts.len() != 3 {
        return false;
    }
    if !is_ascii_digits(parts[0], 4)
        || !is_ascii_digits(parts[1], 2)
        || !is_ascii_digits(parts[2], 2)
    {
        return false;
    }
    let month: u32 = parts[1].parse().unwrap_or(0);
    let day: u32 = parts[2].parse().unwrap_or(0);
    (1..=12).contains(&month) && (1..=31).contains(&day)
}

fn is_valid_toml_time(s: &str) -> bool {
    let (hms, frac_opt) = match s.split_once('.') {
        Some((h, f)) => (h, Some(f)),
        None => (s, None),
    };
    if let Some(frac) = frac_opt {
        if frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
    }
    let parts: Vec<&str> = hms.split(':').collect();
    if parts.len() != 3 {
        return false;
    }
    if !is_ascii_digits(parts[0], 2)
        || !is_ascii_digits(parts[1], 2)
        || !is_ascii_digits(parts[2], 2)
    {
        return false;
    }
    let hour: u32 = parts[0].parse().unwrap_or(99);
    let min: u32 = parts[1].parse().unwrap_or(99);
    let sec: u32 = parts[2].parse().unwrap_or(99);
    hour <= 23 && min <= 59 && sec <= 60
}

fn is_valid_toml_datetime(token: &str) -> bool {
    if is_valid_toml_date(token) || is_valid_toml_time(token) {
        return true;
    }
    if token.len() < 19 {
        return false;
    }
    let bytes = token.as_bytes();
    if !matches!(bytes[10], b'T' | b't' | b' ') {
        return false;
    }
    if !is_valid_toml_date(&token[..10]) {
        return false;
    }
    let rest = &token[11..];
    if let Some(time_part) = rest.strip_suffix(['Z', 'z']) {
        return is_valid_toml_time(time_part);
    }
    if let Some(sign_pos) = rest.rfind(['+', '-']) {
        let time_part = &rest[..sign_pos];
        let tz = &rest[sign_pos + 1..];
        let tz_parts: Vec<&str> = tz.split(':').collect();
        if tz_parts.len() == 2 && is_ascii_digits(tz_parts[0], 2) && is_ascii_digits(tz_parts[1], 2)
        {
            let h: u32 = tz_parts[0].parse().unwrap_or(99);
            let m: u32 = tz_parts[1].parse().unwrap_or(99);
            return h <= 23 && m <= 59 && is_valid_toml_time(time_part);
        }
    }
    is_valid_toml_time(rest)
}

fn is_valid_toml_scalar(token: &str) -> bool {
    matches!(token, "true" | "false")
        || is_valid_toml_int(token)
        || is_valid_toml_float(token)
        || is_valid_toml_datetime(token)
}

fn toml_ensure_table(root: &mut TomlNode, keys: &[String]) -> Result<Vec<TomlStep>, String> {
    let mut cur = root;
    let mut path = Vec::new();
    let last_idx = keys.len().saturating_sub(1);
    for (idx, key) in keys.iter().enumerate() {
        let is_last = idx == last_idx;
        match cur {
            TomlNode::Table {
                inline, entries, ..
            } => {
                if *inline {
                    return Err(format!("cannot extend inline table at '{key}'"));
                }
                let entry = entries
                    .entry(key.clone())
                    .or_insert_with(|| TomlNode::Table {
                        explicit: false,
                        inline: false,
                        entries: HashMap::new(),
                    });
                path.push(TomlStep::Key(key.clone()));
                match entry {
                    TomlNode::Table {
                        explicit, inline, ..
                    } => {
                        if *inline {
                            return Err(format!("cannot reopen inline table '{key}'"));
                        }
                        if is_last {
                            if *explicit {
                                return Err(format!(
                                    "duplicate table header '[{}]'",
                                    keys.join(".")
                                ));
                            }
                            *explicit = true;
                        }
                        cur = entry;
                    }
                    TomlNode::ArrayOfTables(arr) => {
                        if is_last {
                            return Err(format!(
                                "cannot redefine array of tables '{}' as standard table",
                                keys.join(".")
                            ));
                        }
                        let last = arr
                            .len()
                            .checked_sub(1)
                            .ok_or_else(|| format!("empty array of tables '{key}'"))?;
                        path.push(TomlStep::Index(last));
                        let map_ref = &mut arr[last];
                        // Continue traversing inside the last element of the array of tables.
                        return toml_ensure_table_in_map(map_ref, &keys[idx + 1..], path);
                    }
                    TomlNode::Value => {
                        return Err(format!("cannot redefine key '{key}' as table"));
                    }
                }
            }
            _ => return Err(format!("table header conflict at '{key}'")),
        }
    }
    Ok(path)
}

fn toml_ensure_table_in_map(
    entries: &mut HashMap<String, TomlNode>,
    rest: &[String],
    mut path: Vec<TomlStep>,
) -> Result<Vec<TomlStep>, String> {
    let Some((first, tail)) = rest.split_first() else {
        return Ok(path);
    };
    let is_last = tail.is_empty();
    let entry = entries
        .entry(first.clone())
        .or_insert_with(|| TomlNode::Table {
            explicit: false,
            inline: false,
            entries: HashMap::new(),
        });
    path.push(TomlStep::Key(first.clone()));
    match entry {
        TomlNode::Table {
            explicit,
            inline,
            entries: next_map,
        } => {
            if *inline {
                return Err(format!("cannot reopen inline table '{first}'"));
            }
            if is_last {
                if *explicit {
                    return Err(format!("duplicate table header '{first}'"));
                }
                *explicit = true;
                Ok(path)
            } else {
                toml_ensure_table_in_map(next_map, tail, path)
            }
        }
        TomlNode::ArrayOfTables(arr) => {
            if is_last {
                return Err(format!(
                    "cannot redefine array of tables '{first}' as table"
                ));
            }
            let last = arr
                .len()
                .checked_sub(1)
                .ok_or_else(|| format!("empty array of tables '{first}'"))?;
            path.push(TomlStep::Index(last));
            toml_ensure_table_in_map(&mut arr[last], tail, path)
        }
        TomlNode::Value => Err(format!("cannot redefine key '{first}' as table")),
    }
}

fn toml_ensure_array_table(root: &mut TomlNode, keys: &[String]) -> Result<Vec<TomlStep>, String> {
    let (last, prefix) = keys
        .split_last()
        .ok_or_else(|| "empty array table header".to_owned())?;
    let mut cur = root;
    let mut path = Vec::new();
    for key in prefix {
        let map = match cur {
            TomlNode::Table {
                inline, entries, ..
            } => {
                if *inline {
                    return Err(format!("cannot extend inline table at '{key}'"));
                }
                entries
            }
            _ => return Err(format!("cannot traverse non-table at '{key}'")),
        };
        let entry = map.entry(key.clone()).or_insert_with(|| TomlNode::Table {
            explicit: false,
            inline: false,
            entries: HashMap::new(),
        });
        path.push(TomlStep::Key(key.clone()));
        match entry {
            TomlNode::Table { .. } => cur = entry,
            TomlNode::ArrayOfTables(arr) => {
                let idx = arr
                    .len()
                    .checked_sub(1)
                    .ok_or_else(|| format!("empty array table '{key}'"))?;
                path.push(TomlStep::Index(idx));
                // Resolve remaining keys inside arr[idx].
                let remaining = &keys[path
                    .iter()
                    .filter(|s| matches!(s, TomlStep::Key(_)))
                    .count()..];
                return toml_ensure_array_table_in_map(&mut arr[idx], remaining, path);
            }
            TomlNode::Value => return Err(format!("cannot traverse scalar key '{key}'")),
        }
    }
    let TomlNode::Table {
        inline, entries, ..
    } = cur
    else {
        return Err(format!("array table parent is not a table for '{last}'"));
    };
    if *inline {
        return Err(format!("cannot extend inline table at '{last}'"));
    }
    let entry = entries
        .entry(last.clone())
        .or_insert_with(|| TomlNode::ArrayOfTables(Vec::new()));
    let TomlNode::ArrayOfTables(arr) = entry else {
        return Err(format!("key '{last}' is not an array of tables"));
    };
    arr.push(HashMap::new());
    path.push(TomlStep::Key(last.clone()));
    path.push(TomlStep::Index(arr.len() - 1));
    Ok(path)
}

fn toml_ensure_array_table_in_map(
    entries: &mut HashMap<String, TomlNode>,
    rest: &[String],
    mut path: Vec<TomlStep>,
) -> Result<Vec<TomlStep>, String> {
    let Some((first, tail)) = rest.split_first() else {
        return Err("empty array table header".to_owned());
    };
    if tail.is_empty() {
        let entry = entries
            .entry(first.clone())
            .or_insert_with(|| TomlNode::ArrayOfTables(Vec::new()));
        let TomlNode::ArrayOfTables(arr) = entry else {
            return Err(format!("key '{first}' is not an array of tables"));
        };
        arr.push(HashMap::new());
        path.push(TomlStep::Key(first.clone()));
        path.push(TomlStep::Index(arr.len() - 1));
        return Ok(path);
    }
    let entry = entries
        .entry(first.clone())
        .or_insert_with(|| TomlNode::Table {
            explicit: false,
            inline: false,
            entries: HashMap::new(),
        });
    path.push(TomlStep::Key(first.clone()));
    match entry {
        TomlNode::Table {
            inline,
            entries: next_map,
            ..
        } => {
            if *inline {
                return Err(format!("cannot extend inline table at '{first}'"));
            }
            toml_ensure_array_table_in_map(next_map, tail, path)
        }
        TomlNode::ArrayOfTables(arr) => {
            let idx = arr
                .len()
                .checked_sub(1)
                .ok_or_else(|| format!("empty array table '{first}'"))?;
            path.push(TomlStep::Index(idx));
            toml_ensure_array_table_in_map(&mut arr[idx], tail, path)
        }
        TomlNode::Value => Err(format!("cannot traverse scalar key '{first}'")),
    }
}

fn toml_resolve_mut<'a>(
    root: &'a mut TomlNode,
    path: &[TomlStep],
) -> Result<&'a mut HashMap<String, TomlNode>, String> {
    let TomlNode::Table { entries, .. } = root else {
        return Err("TOML root is not a table".to_owned());
    };
    let mut cur_map = entries;
    let mut i = 0usize;
    while i < path.len() {
        match &path[i] {
            TomlStep::Key(k) => {
                let next = cur_map
                    .get_mut(k)
                    .ok_or_else(|| format!("missing table path '{k}'"))?;
                match next {
                    TomlNode::Table { entries, .. } => {
                        cur_map = entries;
                        i += 1;
                    }
                    TomlNode::ArrayOfTables(arr) => {
                        let Some(TomlStep::Index(idx)) = path.get(i + 1) else {
                            return Err(format!("missing array index for '{k}'"));
                        };
                        cur_map = arr
                            .get_mut(*idx)
                            .ok_or_else(|| format!("missing array table element {idx}"))?;
                        i += 2;
                    }
                    TomlNode::Value => return Err(format!("path '{k}' is not a table")),
                }
            }
            TomlStep::Index(idx) => {
                return Err(format!("unexpected array index {idx} in table path"));
            }
        }
    }
    Ok(cur_map)
}

fn toml_insert_dotted_map(
    mut map: &mut HashMap<String, TomlNode>,
    keys: &[String],
    value: TomlNode,
) -> Result<(), String> {
    let (last, prefix) = keys
        .split_last()
        .ok_or_else(|| "empty key path".to_owned())?;
    for key in prefix {
        let entry = map.entry(key.clone()).or_insert_with(|| TomlNode::Table {
            explicit: false,
            inline: false,
            entries: HashMap::new(),
        });
        match entry {
            TomlNode::Table {
                inline, entries, ..
            } => {
                if *inline {
                    return Err(format!("cannot add dotted key to inline table '{key}'"));
                }
                map = entries;
            }
            _ => return Err(format!("cannot traverse non-table key '{key}'")),
        }
    }
    if map.contains_key(last) {
        return Err(format!("duplicate key '{last}'"));
    }
    map.insert(last.clone(), value);
    Ok(())
}

fn toml_insert_dotted(
    target: &mut TomlNode,
    keys: &[String],
    value: TomlNode,
) -> Result<(), String> {
    let TomlNode::Table { entries, .. } = target else {
        return Err("cannot insert into non-table".to_owned());
    };
    toml_insert_dotted_map(entries, keys, value)
}

/// Pure-Rust TOML 1.0 syntax validation (zero external crates).
pub fn toml_parses(text: &str) -> (bool, Option<ParseErr>) {
    let clean = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut validator = TomlValidator::new(clean);
    match validator.parse_document() {
        Ok(()) => (true, None),
        Err(err) => (false, Some(err)),
    }
}

pub fn toml_check(rel_path: &str, before_text: Option<&str>, new_text: &str) -> String {
    if new_text.chars().count() > CHECK_MAX_CHARS {
        return String::new();
    }
    if let Some(before) = before_text {
        if before.chars().count() > CHECK_MAX_CHARS {
            return String::new();
        }
        let (pre_ok, _) = toml_parses(before);
        if !pre_ok {
            return String::new();
        }
    }
    let (post_ok, err) = toml_parses(new_text);
    if post_ok {
        return String::new();
    }
    let where_str = match err {
        Some(e) if e.lineno > 0 => format!("line {} column {}: {}", e.lineno, e.colno, e.msg),
        Some(e) => e.msg,
        None => "invalid TOML".to_owned(),
    };
    let lead = if before_text.is_none() {
        format!("{rel_path} has invalid TOML")
    } else {
        format!("this edit left {rel_path} with invalid TOML (it parsed cleanly before)")
    };
    format!("TOML CHECK: {lead} — {where_str}. Fix it in a follow-up edit.")
}

// ── Pure-Rust YAML Syntax Validator ──────────────────────────────────────────

#[derive(Debug, Clone, Copy)]
struct YamlBlockScalar {
    parent_indent: isize,
    content_indent: Option<usize>,
    explicit_offset: Option<usize>,
}

#[derive(Debug, Clone)]
struct YamlMapScope {
    indent: usize,
    keys: HashSet<String>,
}

fn is_yaml_doc_marker(trimmed: &str, marker: &str) -> bool {
    if !trimmed.starts_with(marker) {
        return false;
    }
    matches!(
        trimmed.as_bytes().get(marker.len()),
        None | Some(b' ' | b'\t')
    )
}

fn parse_yaml_block_scalar_header(after_indicator: &str) -> Result<Option<usize>, String> {
    // Strip trailing comment starting after whitespace (or immediate `#` is invalid per YAML 1.2).
    let mut header = after_indicator;
    if let Some(idx) = header.find('#') {
        if idx == 0 || matches!(header.as_bytes()[idx - 1], b' ' | b'\t') {
            header = &header[..idx];
        } else {
            return Err("block scalar header comment must be preceded by whitespace".to_owned());
        }
    }
    let token = header.trim();
    if token.is_empty() {
        return Ok(None);
    }
    let mut saw_chomp = false;
    let mut indent_digit: Option<usize> = None;
    for ch in token.chars() {
        match ch {
            '-' | '+' if !saw_chomp => saw_chomp = true,
            '1'..='9' if indent_digit.is_none() => {
                indent_digit = Some((ch as u8 - b'0') as usize);
            }
            _ => {
                return Err(format!("invalid block scalar header {token:?}"));
            }
        }
    }
    Ok(indent_digit)
}

/// Find the byte offset of the mapping key separator `:` outside quotes/flow on a single line.
/// Returns `Some((key_slice, colon_byte_idx))` if this line begins a YAML block mapping entry.
fn split_yaml_mapping_line(content: &str) -> Option<(&str, usize)> {
    let bytes = content.as_bytes();
    if bytes.is_empty() || matches!(bytes[0], b'[' | b'{' | b'#' | b'?' | b':') {
        return None;
    }
    let mut i = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut flow_depth = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_single {
            if b == b'\'' {
                if bytes.get(i + 1) == Some(&b'\'') {
                    i += 2;
                    continue;
                }
                in_single = false;
            }
            i += 1;
            continue;
        }
        if in_double {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_double = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'\'' if i == 0 => in_single = true,
            b'"' if i == 0 => in_double = true,
            b'[' | b'{' => flow_depth += 1,
            b']' | b'}' => flow_depth = flow_depth.saturating_sub(1),
            b'#' if i == 0 || matches!(bytes[i - 1], b' ' | b'\t') => break,
            b':' if flow_depth == 0 => {
                let next = bytes.get(i + 1).copied();
                if matches!(next, None | Some(b' ' | b'\t')) {
                    let key = content[..i].trim();
                    if !key.is_empty() {
                        return Some((key, i));
                    }
                    return None;
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn normalize_yaml_key(raw: &str) -> String {
    let t = raw.trim();
    if t.len() >= 2 && t.starts_with('"') && t.ends_with('"') {
        t[1..t.len() - 1].to_owned()
    } else if t.len() >= 2 && t.starts_with('\'') && t.ends_with('\'') {
        t[1..t.len() - 1].replace("''", "'")
    } else {
        t.to_owned()
    }
}

/// Scan a YAML snippet (line or value tail) updating multiline quote & flow-collection states.
/// If `forbid_plain_colon` is true, flags an unquoted `: ` (mapping indicator) inside a plain
/// scalar value when outside flow collections (e.g. `foo: bar: baz`).
fn scan_yaml_tokens(
    segment: &str,
    lineno: usize,
    col_offset: usize,
    active_quote: &mut Option<(char, usize, usize)>,
    flow_stack: &mut Vec<(char, usize, usize)>,
    forbid_plain_colon: bool,
) -> Result<(), ParseErr> {
    let chars: Vec<char> = segment.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        let ch = chars[i];
        let colno = col_offset + i + 1;
        if let Some((q, _, _)) = *active_quote {
            if q == '\'' {
                if ch == '\'' {
                    if chars.get(i + 1) == Some(&'\'') {
                        i += 2;
                        continue;
                    }
                    *active_quote = None;
                }
                i += 1;
                continue;
            }
            // Double-quoted string
            if ch == '\\' {
                if i + 1 >= chars.len() {
                    // Trailing backslash continues across line break in YAML double-quoted strings.
                    break;
                }
                let esc = chars[i + 1];
                let valid = matches!(
                    esc,
                    '0' | 'a'
                        | 'b'
                        | 't'
                        | '\t'
                        | 'n'
                        | 'v'
                        | 'f'
                        | 'r'
                        | 'e'
                        | ' '
                        | '"'
                        | '/'
                        | '\\'
                        | 'N'
                        | '_'
                        | 'L'
                        | 'P'
                        | 'x'
                        | 'u'
                        | 'U'
                );
                if !valid {
                    return Err(ParseErr {
                        lineno,
                        colno,
                        msg: format!("invalid YAML escape sequence '\\{esc}'"),
                    });
                }
                i += 2;
                continue;
            }
            if ch == '"' {
                *active_quote = None;
            }
            i += 1;
            continue;
        }

        // Outside quoted strings
        if ch == '#' && (i == 0 || matches!(chars[i - 1], ' ' | '\t')) {
            break;
        }
        if ch == '\'' || ch == '"' {
            // Only open a quoted scalar if at token boundary (start, after whitespace, or after flow punctuation).
            let at_boundary = i == 0 || matches!(chars[i - 1], ' ' | '\t' | '[' | '{' | ',' | ':');
            if at_boundary {
                *active_quote = Some((ch, lineno, colno));
                i += 1;
                continue;
            }
        }
        match ch {
            '[' | '{' => {
                flow_stack.push((ch, lineno, colno));
            }
            ']' => match flow_stack.pop() {
                Some(('[', _, _)) => {}
                Some((open, ol, oc)) => {
                    return Err(ParseErr {
                        lineno,
                        colno,
                        msg: format!(
                            "mismatched ']' closing '{open}' opened at line {ol} column {oc}"
                        ),
                    });
                }
                None => {
                    return Err(ParseErr {
                        lineno,
                        colno,
                        msg: "unexpected ']' without matching '['".to_owned(),
                    });
                }
            },
            '}' => match flow_stack.pop() {
                Some(('{', _, _)) => {}
                Some((open, ol, oc)) => {
                    return Err(ParseErr {
                        lineno,
                        colno,
                        msg: format!(
                            "mismatched '}}' closing '{open}' opened at line {ol} column {oc}"
                        ),
                    });
                }
                None => {
                    return Err(ParseErr {
                        lineno,
                        colno,
                        msg: "unexpected '}' without matching '{'".to_owned(),
                    });
                }
            },
            ':' if forbid_plain_colon && flow_stack.is_empty() => {
                let next = chars.get(i + 1).copied();
                if matches!(next, Some(' ' | '\t')) {
                    return Err(ParseErr {
                        lineno,
                        colno,
                        msg: "mapping values are not allowed in this context (quote scalar containing ': ')".to_owned(),
                    });
                }
            }
            _ => {}
        }
        i += 1;
    }
    Ok(())
}

/// Pure-Rust YAML syntax validator (zero external crates).
/// Catches tab indentation, unclosed quotes, invalid double-quote escapes,
/// mismatched/unclosed flow `[]`/`{}`, malformed block-scalar headers,
/// unquoted `: ` in plain mapping values, bad block dedents, and duplicate
/// keys in the same block mapping scope.
pub fn yaml_parses(text: &str) -> (bool, Option<ParseErr>) {
    let clean = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut block_scalar: Option<YamlBlockScalar> = None;
    let mut active_quote: Option<(char, usize, usize)> = None;
    let mut flow_stack: Vec<(char, usize, usize)> = Vec::new();
    let mut map_scopes: Vec<YamlMapScope> = Vec::new();
    let mut expects_nested_at: Option<usize> = None;
    let mut prev_scalar_indent: Option<usize> = None;

    for (idx, raw_line) in clean.lines().enumerate() {
        let lineno = idx + 1;
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let trimmed = line.trim();

        // 1. Continue multiline quoted string if open.
        if active_quote.is_some() {
            if let Err(err) =
                scan_yaml_tokens(line, lineno, 0, &mut active_quote, &mut flow_stack, false)
            {
                return (false, Some(err));
            }
            continue;
        }

        // 2. Continue active block scalar (`|` or `>`) until dedent.
        if let Some(mut bs) = block_scalar {
            if trimmed.is_empty() {
                continue;
            }
            let leading_spaces = line.bytes().take_while(|&b| b == b' ').count();
            let doc_boundary = leading_spaces == 0
                && (is_yaml_doc_marker(line, "---") || is_yaml_doc_marker(line, "..."));
            if !doc_boundary {
                let effective_min = match bs.content_indent {
                    Some(ci) => ci,
                    None => {
                        if let Some(off) = bs.explicit_offset {
                            ((bs.parent_indent + off as isize).max(0)) as usize
                        } else if (leading_spaces as isize) > bs.parent_indent {
                            bs.content_indent = Some(leading_spaces);
                            block_scalar = Some(bs);
                            continue;
                        } else {
                            usize::MAX
                        }
                    }
                };
                if leading_spaces >= effective_min {
                    if bs.content_indent.is_none() {
                        bs.content_indent = Some(effective_min);
                        block_scalar = Some(bs);
                    }
                    continue;
                }
            }
            // Block scalar ended; fall through and parse this line normally.
            block_scalar = None;
        }

        // 3. Inside open flow collection (`[` or `{`), only scan tokens (tabs allowed in flow).
        if !flow_stack.is_empty() {
            if is_yaml_doc_marker(line, "---") || is_yaml_doc_marker(line, "...") {
                if let Some((open, ol, oc)) = flow_stack.last().copied() {
                    return (
                        false,
                        Some(ParseErr {
                            lineno: ol,
                            colno: oc,
                            msg: format!(
                                "unclosed '{open}' before document marker at line {lineno}"
                            ),
                        }),
                    );
                }
            }
            if let Err(err) =
                scan_yaml_tokens(line, lineno, 0, &mut active_quote, &mut flow_stack, false)
            {
                return (false, Some(err));
            }
            continue;
        }

        // 4. Skip blank / comment-only lines.
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }

        // 5. Directives and document markers at column 0.
        if line.starts_with('%') && map_scopes.is_empty() {
            continue;
        }
        if is_yaml_doc_marker(line, "---") || is_yaml_doc_marker(line, "...") {
            map_scopes.clear();
            expects_nested_at = None;
            prev_scalar_indent = None;
            let tail = line[3..].trim_start();
            if !tail.is_empty() && !tail.starts_with('#') {
                if let Err(err) =
                    scan_yaml_tokens(tail, lineno, 3, &mut active_quote, &mut flow_stack, false)
                {
                    return (false, Some(err));
                }
            }
            continue;
        }

        // 6. Reject leading tabs in block indentation.
        let mut indent = 0usize;
        for (byte_i, b) in line.bytes().enumerate() {
            match b {
                b' ' => indent += 1,
                b'\t' => {
                    return (
                        false,
                        Some(ParseErr {
                            lineno,
                            colno: byte_i + 1,
                            msg: "tabs are not allowed for indentation in YAML".to_owned(),
                        }),
                    );
                }
                _ => break,
            }
        }

        // 7. Strip leading sequence markers (`- ` or bare `-`), tracking effective content column.
        let mut content = &line[indent..];
        let mut content_col = indent;
        let mut saw_seq_dash = false;
        while content == "-" || content.starts_with("- ") || content.starts_with("-\t") {
            saw_seq_dash = true;
            // Starting a new sequence element resets any mapping scope strictly deeper than the dash
            // (preserving a parent mapping at the same column for zero-indent sequences like `tags:\n- a`).
            while map_scopes.last().is_some_and(|s| s.indent > content_col) {
                map_scopes.pop();
            }
            expects_nested_at = Some(content_col);
            prev_scalar_indent = None;
            if content == "-" {
                content = "";
                break;
            }
            let rest = &content[1..];
            let ws = rest
                .bytes()
                .take_while(|&b| b == b' ' || b == b'\t')
                .count();
            content = &rest[ws..];
            content_col += 1 + ws;
        }

        if content.is_empty() || content.starts_with('#') {
            continue;
        }

        // Sequence item carrying a block scalar directly (`- |` or `- >`).
        if saw_seq_dash && (content.starts_with('|') || content.starts_with('>')) {
            match parse_yaml_block_scalar_header(&content[1..]) {
                Ok(explicit_offset) => {
                    block_scalar = Some(YamlBlockScalar {
                        parent_indent: indent as isize,
                        content_indent: None,
                        explicit_offset,
                    });
                    continue;
                }
                Err(msg) => {
                    return (
                        false,
                        Some(ParseErr {
                            lineno,
                            colno: content_col + 1,
                            msg,
                        }),
                    );
                }
            }
        }

        // 8. Check if this line is a block mapping entry (`key: ...`).
        if let Some((raw_key, colon_idx)) = split_yaml_mapping_line(content) {
            // Validate indentation alignment for non-sequence mapping lines.
            if !saw_seq_dash {
                while map_scopes.last().is_some_and(|s| s.indent > content_col) {
                    map_scopes.pop();
                }
                if let Some(prev_sc_ind) = prev_scalar_indent {
                    if content_col > prev_sc_ind
                        && expects_nested_at.is_none_or(|e| content_col <= e)
                    {
                        return (
                            false,
                            Some(ParseErr {
                                lineno,
                                colno: content_col + 1,
                                msg: "bad indentation: unexpected nested mapping entry".to_owned(),
                            }),
                        );
                    }
                }
                let matches_existing = map_scopes.last().is_some_and(|s| s.indent == content_col);
                let allowed_nested = expects_nested_at.is_some_and(|e| content_col > e);
                if !matches_existing && !allowed_nested && !map_scopes.is_empty() {
                    let expected = map_scopes.last().map(|s| s.indent).unwrap_or(0);
                    return (
                        false,
                        Some(ParseErr {
                            lineno,
                            colno: content_col + 1,
                            msg: format!(
                                "bad indentation: expected column {} (or nested block), got column {}",
                                expected + 1,
                                content_col + 1
                            ),
                        }),
                    );
                }
            }

            let norm_key = normalize_yaml_key(raw_key);
            if map_scopes.last().is_none_or(|s| s.indent < content_col) {
                map_scopes.push(YamlMapScope {
                    indent: content_col,
                    keys: HashSet::new(),
                });
            }
            if norm_key != "<<" {
                if let Some(scope) = map_scopes.last_mut() {
                    if !scope.keys.insert(norm_key.clone()) {
                        return (
                            false,
                            Some(ParseErr {
                                lineno,
                                colno: content_col + 1,
                                msg: format!("duplicate mapping key {norm_key:?}"),
                            }),
                        );
                    }
                }
            }

            // Inspect the value after `:`
            let after_colon = &content[colon_idx + 1..];
            let val_ws = after_colon
                .bytes()
                .take_while(|&b| b == b' ' || b == b'\t')
                .count();
            let val = &after_colon[val_ws..];
            let val_col = content_col + colon_idx + 1 + val_ws;

            if val.is_empty() || val.starts_with('#') {
                expects_nested_at = Some(content_col);
                prev_scalar_indent = None;
                continue;
            }

            // Skip optional YAML anchor `&name` or tag `!tag` prefix before inspecting block indicator.
            let mut val_check = val;
            loop {
                let t = val_check.trim_start();
                if t.starts_with('&') || t.starts_with('!') {
                    if let Some(sp) = t.find([' ', '\t']) {
                        val_check = t[sp..].trim_start();
                        continue;
                    }
                    // Anchor/tag alone on line -> nested value on following line.
                    val_check = "";
                }
                break;
            }
            if val_check.is_empty() || val_check.starts_with('#') {
                expects_nested_at = Some(content_col);
                prev_scalar_indent = None;
                continue;
            }

            if val_check.starts_with('|') || val_check.starts_with('>') {
                match parse_yaml_block_scalar_header(&val_check[1..]) {
                    Ok(explicit_offset) => {
                        block_scalar = Some(YamlBlockScalar {
                            parent_indent: content_col as isize,
                            content_indent: None,
                            explicit_offset,
                        });
                        expects_nested_at = None;
                        prev_scalar_indent = None;
                        continue;
                    }
                    Err(msg) => {
                        return (
                            false,
                            Some(ParseErr {
                                lineno,
                                colno: val_col + 1,
                                msg,
                            }),
                        );
                    }
                }
            }

            if let Err(err) = scan_yaml_tokens(
                val,
                lineno,
                val_col,
                &mut active_quote,
                &mut flow_stack,
                true,
            ) {
                return (false, Some(err));
            }
            expects_nested_at = None;
            prev_scalar_indent = Some(content_col);
            continue;
        }

        // 9. Plain scalar continuation, sequence scalar, or flow collection start.
        if let Err(err) = scan_yaml_tokens(
            content,
            lineno,
            content_col,
            &mut active_quote,
            &mut flow_stack,
            false,
        ) {
            return (false, Some(err));
        }
    }

    if let Some((q, line, col)) = active_quote {
        return (
            false,
            Some(ParseErr {
                lineno: line,
                colno: col,
                msg: format!("unterminated {q}...{q} quoted string"),
            }),
        );
    }
    if let Some((open, line, col)) = flow_stack.last().copied() {
        return (
            false,
            Some(ParseErr {
                lineno: line,
                colno: col,
                msg: format!("unclosed flow collection '{open}'"),
            }),
        );
    }

    (true, None)
}

pub fn yaml_check(rel_path: &str, before_text: Option<&str>, new_text: &str) -> String {
    if new_text.chars().count() > CHECK_MAX_CHARS {
        return String::new();
    }
    if let Some(before) = before_text {
        if before.chars().count() > CHECK_MAX_CHARS {
            return String::new();
        }
        let (pre_ok, _) = yaml_parses(before);
        if !pre_ok {
            return String::new();
        }
    }
    let (post_ok, err) = yaml_parses(new_text);
    if post_ok {
        return String::new();
    }
    let where_str = match err {
        Some(e) if e.lineno > 0 => format!("line {} column {}: {}", e.lineno, e.colno, e.msg),
        Some(e) => e.msg,
        None => "invalid YAML".to_owned(),
    };
    let lead = if before_text.is_none() {
        format!("{rel_path} has invalid YAML")
    } else {
        format!("this edit left {rel_path} with invalid YAML (it parsed cleanly before)")
    };
    format!("YAML CHECK: {lead} — {where_str}. Fix it in a follow-up edit.")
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

    #[test]
    fn toml_validator_accepts_repo_cargo_manifests_and_catches_errors() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        for rel in [
            "Cargo.toml",
            "packages/tofu-project/Cargo.toml",
            "packages/tofu-core-rs/Cargo.toml",
        ] {
            let text = fs::read_to_string(repo.join(rel)).unwrap();
            let (ok, err) = toml_parses(&text);
            assert!(ok, "{rel} failed TOML validation: {err:?}");
        }

        let valid = r#"
[package]
name = "demo"
version = "0.1.0"
published = 2026-12-16T10:20:30Z
hex = 0xdead_beef
pi = 3.141_59
inf_val = +inf
notes = """
hello \
world"""
raw = '''a\nb'''
inline = { a = 1, b.c = true }

[a.b]
x = 1

[a]
y = 2

[[items]]
name = "one"
[[items]]
name = "two"
"#;
        assert_eq!(toml_parses(valid), (true, None));

        // Broken TOML: missing closing quote
        let (ok1, err1) = toml_parses("[package]\nname = \"unclosed\n");
        assert!(!ok1);
        assert_eq!(err1.as_ref().unwrap().lineno, 2);

        // Broken TOML: duplicate key
        let (ok2, err2) = toml_parses("[package]\nname = \"a\"\nname = \"b\"\n");
        assert!(!ok2);
        assert!(err2.as_ref().unwrap().msg.contains("duplicate key"));

        // Broken TOML: unquoted bare string value
        let (ok3, err3) = toml_parses("key = not-a-date\n");
        assert!(!ok3);
        assert!(err3.is_some());

        // Broken TOML: duplicate explicit table header
        let (ok4, err4) = toml_parses("[sec]\na = 1\n[sec]\nb = 2\n");
        assert!(!ok4);
        assert!(err4.as_ref().unwrap().msg.contains("duplicate table"));

        let note = toml_check("Cargo.toml", None, "[package\nname = \"x\"\n");
        assert!(note.contains("TOML CHECK:"), "{note}");
    }

    #[test]
    fn yaml_validator_accepts_real_repo_yaml_and_catches_syntax_errors() {
        let valid_complex = r#"
%YAML 1.2
---
name: CI Pipeline
on:
  push:
    branches: [main, "release/*"]
defaults: &defs
  timeout: 30
jobs:
  build:
    <<: *defs
    env:
      URL: https://example.com:8443/path
      MSG: "hello: world"
      SINGLE: 'it''s fine: ok'
    steps:
      - name: Run build
        run: |
          echo "tabs	ok inside block scalar"
          if [ 1 -eq 1 ]; then
            echo "foo: bar"
          fi
      - name: Second step
        run: >-
          folded
          scalar
...
"#;
        assert_eq!(yaml_parses(valid_complex), (true, None));

        // Walk real `.yml` / `.yaml` files in repo to guarantee zero false positives.
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        for dir in [repo.join(".github/workflows"), repo.join("contracts")] {
            if let Ok(entries) = fs::read_dir(&dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if matches!(
                        path.extension().and_then(|e| e.to_str()),
                        Some("yml" | "yaml")
                    ) {
                        let text = fs::read_to_string(&path).unwrap();
                        let (ok, err) = yaml_parses(&text);
                        assert!(
                            ok,
                            "real repo YAML {} failed validation: {err:?}",
                            path.display()
                        );
                    }
                }
            }
        }

        // Tab indentation error
        let (ok_tab, err_tab) = yaml_parses("root:\n\tchild: 1\n");
        assert!(!ok_tab);
        assert_eq!(err_tab.as_ref().unwrap().lineno, 2);
        assert!(err_tab.as_ref().unwrap().msg.contains("tabs"));

        // Unclosed flow bracket
        let (ok_flow, err_flow) = yaml_parses("items: [1, 2, 3\n");
        assert!(!ok_flow);
        assert!(err_flow.as_ref().unwrap().msg.contains("unclosed"));

        // Unclosed quote
        let (ok_q, err_q) = yaml_parses("name: \"unterminated\n");
        assert!(!ok_q);
        assert!(err_q.as_ref().unwrap().msg.contains("unterminated"));

        // Duplicate key in same mapping
        let (ok_dup, err_dup) = yaml_parses("a:\n  x: 1\n  x: 2\n");
        assert!(!ok_dup);
        assert!(err_dup
            .as_ref()
            .unwrap()
            .msg
            .contains("duplicate mapping key"));

        // Unquoted `: ` in plain mapping value
        let (ok_col, err_col) = yaml_parses("title: foo: bar\n");
        assert!(!ok_col);
        assert!(err_col.is_some());

        // Bad dedent
        let (ok_ded, err_ded) = yaml_parses("a:\n    b: 1\n  c: 2\n");
        assert!(!ok_ded);
        assert!(err_ded.as_ref().unwrap().msg.contains("bad indentation"));

        let note = yaml_check("config.yaml", None, "items: [1, 2}\n");
        assert!(note.contains("YAML CHECK:"), "{note}");
    }

    #[test]
    fn ccdb_build_command_handles_compile_commands_and_standalone_fallback() {
        let dir = std::env::temp_dir().join(format!(
            "tofu-ccdb-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("src")).unwrap();
        let src = dir.join("src/main.c");
        fs::write(&src, "int main(void) { return 0; }\n").unwrap();
        clear_ccdb_cache();

        // Without compile_commands.json -> standalone fallback
        let standalone = build_c_syntax_check_command(&src, &dir).unwrap();
        assert!(!standalone.from_ccdb);
        assert_eq!(standalone.lang, "c");
        assert_eq!(standalone.args.last().map(String::as_str), Some("-"));

        // With compile_commands.json (including ccache wrapper)
        let ccdb = json!([
            {
                "directory": dir.to_string_lossy(),
                "file": "src/main.c",
                "arguments": ["ccache", "gcc", "-std=c11", "-DTEST_FLAG=1", "-c", "src/main.c", "-o", "main.o"]
            }
        ]);
        fs::write(dir.join("compile_commands.json"), ccdb.to_string()).unwrap();
        clear_ccdb_cache();

        let from_db = build_c_syntax_check_command(&src, &dir).unwrap();
        assert!(from_db.from_ccdb);
        assert_eq!(from_db.compiler, "gcc");
        assert!(from_db.args.contains(&"-std=c11".to_owned()));
        assert!(from_db.args.contains(&"-DTEST_FLAG=1".to_owned()));
        assert!(!from_db.args.contains(&"-c".to_owned()));
        assert!(!from_db.args.contains(&"main.o".to_owned()));
        assert_eq!(from_db.args.last().map(String::as_str), Some("-"));

        let _ = fs::remove_dir_all(&dir);
    }
}
