//! Native Rust implementation of `storagectl cutover-check`
//! (`lib/storage/storage_boundary.py::cutover_report`).

use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{json, Value};

use crate::error::StorageError;
use crate::lease::hostname;

const DRIVERS: &[&str] = &["sqlite3", "psycopg", "psycopg2"];
const BANNED_CALLS: &[&str] = &[
    "get_thread_db",
    "pooled_db",
    "write_transaction",
    "db_execute_with_retry",
    "allocate_scoped_sequence",
    "lock_scoped_sequence",
];
const TRANSACTION_METHODS: &[&str] = &["cursor", "commit", "rollback"];
const DATABASE_RECEIVER_NAMES: &[&str] = &[
    "conn",
    "connection",
    "connections",
    "cur",
    "cursor",
    "database",
    "db",
    "session",
    "transaction",
    "tx",
    "unit_of_work",
    "uow",
];
const SQL_PREFIXES: &[&str] = &[
    "select ",
    "insert ",
    "update ",
    "delete ",
    "create ",
    "alter ",
    "drop ",
    "pragma ",
    "begin ",
    "commit ",
    "rollback ",
    "vacuum ",
];
const NON_AUTHORITY_EXEMPT_PATHS: &[&str] = &[
    "lib/project_mod/impact_cache.py",
    "lib/storage/storage_capabilities.py",
];

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Violation {
    path: String,
    line: usize,
    capability: String,
}

#[derive(Debug, Clone)]
enum TokKind {
    Ident(String),
    Str(String),
    Dot,
    LParen,
    RParen,
    LBracket,
    RBracket,
    Eq,
    Comma,
    Newline,
    Other,
}

#[derive(Debug, Clone)]
struct Token {
    kind: TokKind,
    line: usize,
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b >= 0x80
}

fn is_ident_cont(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80
}

fn is_string_prefix(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 2
        && s.bytes().all(|b| matches!(b, b'r' | b'R' | b'b' | b'B' | b'u' | b'U' | b'f' | b'F'))
}

fn tokenize_python(source: &str) -> Vec<Token> {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut line = 1usize;
    let mut tokens = Vec::new();

    while i < len {
        let b = bytes[i];
        if b == b' ' || b == b'\t' || b == b'\r' || b == b'\x0c' {
            i += 1;
            continue;
        }
        if b == b'\\' && i + 1 < len && (bytes[i + 1] == b'\n' || (bytes[i + 1] == b'\r' && i + 2 < len && bytes[i + 2] == b'\n')) {
            i += if bytes[i + 1] == b'\r' { 3 } else { 2 };
            line += 1;
            continue;
        }
        if b == b'\n' {
            tokens.push(Token { kind: TokKind::Newline, line });
            line += 1;
            i += 1;
            continue;
        }
        if b == b'#' {
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'\'' || b == b'"' {
            let start_line = line;
            let (val, next_i, next_line) = scan_string(source, i, line);
            tokens.push(Token { kind: TokKind::Str(val), line: start_line });
            i = next_i;
            line = next_line;
            continue;
        }
        if is_ident_start(b) {
            let start = i;
            let start_line = line;
            while i < len && is_ident_cont(bytes[i]) {
                i += 1;
            }
            let word = &source[start..i];
            if i < len && (bytes[i] == b'\'' || bytes[i] == b'"') && is_string_prefix(word) {
                let is_fstring = word.bytes().any(|c| c == b'f' || c == b'F');
                let (val, next_i, next_line) = scan_string(source, i, line);
                // f-strings are not constant strings in Python AST; emit as Other so literal SQL checks match AST.
                if is_fstring {
                    tokens.push(Token { kind: TokKind::Other, line: start_line });
                } else {
                    tokens.push(Token { kind: TokKind::Str(val), line: start_line });
                }
                i = next_i;
                line = next_line;
            } else {
                tokens.push(Token { kind: TokKind::Ident(word.to_owned()), line: start_line });
            }
            continue;
        }
        let kind = match b {
            b'.' => TokKind::Dot,
            b'(' => TokKind::LParen,
            b')' => TokKind::RParen,
            b'[' => TokKind::LBracket,
            b']' => TokKind::RBracket,
            b',' => TokKind::Comma,
            b'=' => {
                if i + 1 < len && bytes[i + 1] == b'=' {
                    i += 1;
                    TokKind::Other
                } else {
                    TokKind::Eq
                }
            }
            _ => TokKind::Other,
        };
        tokens.push(Token { kind, line });
        i += 1;
    }
    tokens
}

fn scan_string(source: &str, mut i: usize, mut line: usize) -> (String, usize, usize) {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let quote = bytes[i];
    let triple = i + 2 < len && bytes[i + 1] == quote && bytes[i + 2] == quote;
    i += if triple { 3 } else { 1 };
    let mut out = String::new();
    while i < len {
        let b = bytes[i];
        if b == b'\\' && i + 1 < len {
            let next = bytes[i + 1];
            if next == b'\n' {
                line += 1;
                i += 2;
                continue;
            }
            match next {
                b'n' => out.push('\n'),
                b't' => out.push('\t'),
                b'r' => out.push('\r'),
                b'\\' => out.push('\\'),
                b'\'' => out.push('\''),
                b'"' => out.push('"'),
                other => {
                    out.push('\\');
                    out.push(other as char);
                }
            }
            i += 2;
            continue;
        }
        if triple {
            if i + 2 < len && bytes[i] == quote && bytes[i + 1] == quote && bytes[i + 2] == quote {
                i += 3;
                break;
            }
        } else if b == quote {
            i += 1;
            break;
        }
        if b == b'\n' {
            line += 1;
            if !triple {
                i += 1;
                break;
            }
        }
        if let Some(ch) = source[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    (out, i, line)
}

fn is_database_shaped_chain(chain: &[String]) -> bool {
    for raw in chain {
        let ident = raw.trim_matches('_').to_ascii_lowercase();
        if DATABASE_RECEIVER_NAMES.contains(&ident.as_str()) {
            return true;
        }
        if ["db_", "database_", "conn_", "connection_", "cursor_", "transaction_"]
            .iter()
            .any(|p| ident.starts_with(p))
        {
            return true;
        }
        if ["_db", "_database", "_conn", "_connection", "_cursor", "_transaction"]
            .iter()
            .any(|s| ident.ends_with(s))
        {
            return true;
        }
    }
    false
}

/// Extract attribute chain ending immediately before token index `dot_idx`.
fn extract_receiver_chain(tokens: &[Token], dot_idx: usize) -> Vec<String> {
    let mut parts = Vec::new();
    let mut idx = dot_idx;
    loop {
        if idx == 0 {
            break;
        }
        idx -= 1;
        // Skip subscript like `pool[0]`
        if matches!(tokens[idx].kind, TokKind::RBracket) {
            let mut depth = 1usize;
            while idx > 0 && depth > 0 {
                idx -= 1;
                match tokens[idx].kind {
                    TokKind::RBracket => depth += 1,
                    TokKind::LBracket => depth -= 1,
                    _ => {}
                }
            }
            if idx == 0 {
                break;
            }
            idx -= 1;
        }
        if let TokKind::Ident(ref name) = tokens[idx].kind {
            parts.push(name.clone());
            if idx > 0 && matches!(tokens[idx - 1].kind, TokKind::Dot) {
                idx -= 1;
                continue;
            }
        }
        break;
    }
    parts.reverse();
    parts
}

/// Inspect the arguments of a call whose `(` is at `lparen_idx`.
/// Returns `(has_any_args, first_literal_string)`.
fn inspect_call_args(tokens: &[Token], lparen_idx: usize) -> (bool, Option<String>) {
    let mut i = lparen_idx + 1;
    let len = tokens.len();
    while i < len && matches!(tokens[i].kind, TokKind::Newline) {
        i += 1;
    }
    if i >= len || matches!(tokens[i].kind, TokKind::RParen) {
        return (false, None);
    }
    // Check if first argument is a string literal (possibly adjacent concatenated string literals).
    let mut first_str: Option<String> = None;
    let mut j = i;
    if let TokKind::Str(ref s) = tokens[j].kind {
        let mut combined = s.clone();
        j += 1;
        loop {
            while j < len && matches!(tokens[j].kind, TokKind::Newline) {
                j += 1;
            }
            if j < len {
                if let TokKind::Str(ref more) = tokens[j].kind {
                    combined.push_str(more);
                    j += 1;
                    continue;
                }
            }
            break;
        }
        if j < len && matches!(tokens[j].kind, TokKind::Comma | TokKind::RParen) {
            first_str = Some(combined);
        }
    }
    (true, first_str)
}

fn scan_python_file(path: &Path, relative: &str) -> Vec<Violation> {
    let source = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(_) => {
            return vec![Violation {
                path: relative.to_owned(),
                line: 0,
                capability: "unscannable_python".into(),
            }];
        }
    };
    let tokens = tokenize_python(&source);
    let len = tokens.len();
    let mut violations = Vec::new();
    let mut socket_names: HashSet<String> = HashSet::new();
    socket_names.insert("socket".into());

    // Pass 1: imports and socket assignments.
    let mut i = 0usize;
    while i < len {
        match &tokens[i].kind {
            TokKind::Ident(word) if word == "import" => {
                // Only treat as import statement if at line start or after `;` / newline (not `from X import`).
                let is_from_import = i >= 2 && matches!(&tokens[i - 1].kind, TokKind::Ident(_));
                if !is_from_import {
                    let stmt_line = tokens[i].line;
                    let mut j = i + 1;
                    while j < len && !matches!(tokens[j].kind, TokKind::Newline) {
                        if let TokKind::Ident(mod_root) = &tokens[j].kind {
                            let root = mod_root.clone();
                            let mut alias = root.clone();
                            j += 1;
                            while j + 1 < len && matches!(tokens[j].kind, TokKind::Dot) {
                                j += 2;
                            }
                            if j + 1 < len {
                                if let TokKind::Ident(kw) = &tokens[j].kind {
                                    if kw == "as" {
                                        if let TokKind::Ident(as_name) = &tokens[j + 1].kind {
                                            alias = as_name.clone();
                                            j += 2;
                                        }
                                    }
                                }
                            }
                            if root == "websockets" {
                                socket_names.insert(alias);
                            }
                            if DRIVERS.contains(&root.as_str()) {
                                violations.push(Violation {
                                    path: relative.to_owned(),
                                    line: stmt_line,
                                    capability: "database_driver_import".into(),
                                });
                            }
                            if j < len && matches!(tokens[j].kind, TokKind::Comma) {
                                j += 1;
                            }
                        } else {
                            j += 1;
                        }
                    }
                    i = j;
                    continue;
                }
            }
            TokKind::Ident(word) if word == "from" => {
                let stmt_line = tokens[i].line;
                let mut j = i + 1;
                let mut module_parts = Vec::new();
                let mut leading_dot = false;
                while j < len && matches!(tokens[j].kind, TokKind::Dot) {
                    leading_dot = true;
                    j += 1;
                }
                while j < len {
                    match &tokens[j].kind {
                        TokKind::Ident(part) if part != "import" => {
                            module_parts.push(part.clone());
                            j += 1;
                        }
                        TokKind::Dot => j += 1,
                        _ => break,
                    }
                }
                if j < len && matches!(&tokens[j].kind, TokKind::Ident(w) if w == "import") {
                    j += 1;
                    if !leading_dot {
                        if let Some(root) = module_parts.first() {
                            if DRIVERS.contains(&root.as_str()) {
                                violations.push(Violation {
                                    path: relative.to_owned(),
                                    line: stmt_line,
                                    capability: "database_driver_import".into(),
                                });
                            }
                            if module_parts.len() == 1 && root == "socket" {
                                // Collect imported socket names (handle optional parens).
                                let mut in_parens = false;
                                while j < len {
                                    match &tokens[j].kind {
                                        TokKind::LParen => {
                                            in_parens = true;
                                            j += 1;
                                        }
                                        TokKind::RParen => {
                                            j += 1;
                                            break;
                                        }
                                        TokKind::Newline if !in_parens => break,
                                        TokKind::Ident(name) => {
                                            let mut bound = name.clone();
                                            j += 1;
                                            if j + 1 < len && matches!(&tokens[j].kind, TokKind::Ident(kw) if kw == "as")
                                            {
                                                if let TokKind::Ident(as_name) = &tokens[j + 1].kind {
                                                    bound = as_name.clone();
                                                    j += 2;
                                                }
                                            }
                                            socket_names.insert(bound);
                                        }
                                        _ => j += 1,
                                    }
                                }
                            }
                        }
                    }
                }
                i = j;
                continue;
            }
            // Track `<name> = <expr>.socket(...)`
            TokKind::Ident(lhs) if i + 1 < len && matches!(tokens[i + 1].kind, TokKind::Eq) => {
                let mut j = i + 2;
                while j < len && !matches!(tokens[j].kind, TokKind::Newline) {
                    if j + 2 < len
                        && matches!(tokens[j].kind, TokKind::Dot)
                        && matches!(&tokens[j + 1].kind, TokKind::Ident(a) if a == "socket")
                        && matches!(tokens[j + 2].kind, TokKind::LParen)
                    {
                        socket_names.insert(lhs.clone());
                        break;
                    }
                    j += 1;
                }
            }
            _ => {}
        }
        i += 1;
    }

    // Pass 2: call expressions.
    for idx in 0..len {
        let TokKind::Ident(ref name) = tokens[idx].kind else { continue };
        if idx + 1 >= len || !matches!(tokens[idx + 1].kind, TokKind::LParen) {
            continue;
        }
        // Skip function/class definitions (`def foo(` or `class foo(`).
        if idx > 0 && matches!(&tokens[idx - 1].kind, TokKind::Ident(kw) if kw == "def" || kw == "class") {
            continue;
        }
        let call_line = tokens[idx].line;
        let is_attr = idx > 0 && matches!(tokens[idx - 1].kind, TokKind::Dot);
        if !is_attr {
            if BANNED_CALLS.contains(&name.as_str()) {
                violations.push(Violation {
                    path: relative.to_owned(),
                    line: call_line,
                    capability: name.clone(),
                });
            }
            continue;
        }
        let receiver = extract_receiver_chain(&tokens, idx - 1);
        if TRANSACTION_METHODS.contains(&name.as_str()) && is_database_shaped_chain(&receiver) {
            violations.push(Violation {
                path: relative.to_owned(),
                line: call_line,
                capability: format!("direct_{name}"),
            });
            continue;
        }
        if matches!(name.as_str(), "connect" | "execute" | "executemany") {
            if name == "connect" && receiver.len() == 1 && socket_names.contains(&receiver[0]) {
                continue;
            }
            let (has_args, first_literal) = inspect_call_args(&tokens, idx + 1);
            let connects_database = name == "connect" && (is_database_shaped_chain(&receiver) || has_args);
            let sql_literal = first_literal.as_deref().is_some_and(|lit| {
                let trimmed = lit.trim_start().to_ascii_lowercase();
                SQL_PREFIXES.iter().any(|prefix| trimmed.starts_with(prefix))
            });
            if connects_database || sql_literal {
                violations.push(Violation {
                    path: relative.to_owned(),
                    line: call_line,
                    capability: format!("direct_{name}"),
                });
            }
        }
    }

    let plugin_cb = ["tofu", ".schema"].concat();
    if source.contains(&plugin_cb) {
        violations.push(Violation {
            path: relative.to_owned(),
            line: 0,
            capability: "executable_plugin_schema_callback".into(),
        });
    }
    violations
}

fn walk_python_files(root: &Path, dir: &Path, out: &mut Vec<String>) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str.starts_with('.') {
            continue;
        }
        let path = entry.path();
        if path.is_dir() {
            walk_python_files(root, &path, out);
        } else if name_str.ends_with(".py") {
            if let Ok(rel) = path.strip_prefix(root) {
                out.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
    }
}

fn list_source_python_files(project_root: &Path) -> Vec<String> {
    let mut indexed: Vec<String> = Vec::new();
    let git_ok = Command::new("git")
        .args(["ls-files", "-co", "--exclude-standard", "--", "lib", "routes", "server.py"])
        .current_dir(project_root)
        .output()
        .ok()
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).lines().map(ToOwned::to_owned).collect::<Vec<_>>());
    if let Some(files) = git_ok {
        indexed = files;
    } else {
        for rel in ["lib", "routes", "server.py"] {
            let p = project_root.join(rel);
            if p.is_file() {
                indexed.push(rel.to_owned());
            } else if p.is_dir() {
                walk_python_files(project_root, &p, &mut indexed);
            }
        }
    }
    let unique: BTreeSet<String> = indexed
        .into_iter()
        .filter(|rel| rel.ends_with(".py"))
        .filter(|rel| {
            !rel.starts_with("lib/storage_authority_sql/")
                && !rel.starts_with("lib/storage/tofudb_migration/")
                && !NON_AUTHORITY_EXEMPT_PATHS.contains(&rel.as_str())
        })
        .collect();
    unique.into_iter().collect()
}

fn pid_is_alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    if unsafe { libc::kill(pid as libc::pid_t, 0) } == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

fn owner_record(path: &Path, kind: &str) -> Value {
    let file_name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let present = path.is_file();
    if !present {
        return json!({
            "kind": kind,
            "path": file_name,
            "present": false,
            "active": false,
            "pid": Value::Null,
            "host": Value::Null,
            "status": "absent",
        });
    }
    let parsed = (|| -> Result<(i32, String, String), ()> {
        let content = fs::read_to_string(path).map_err(|_| ())?;
        if kind == "web" {
            let first = content.lines().next().unwrap_or("").trim();
            let (pid_text, host) = first.split_once('@').ok_or(())?;
            if pid_text.is_empty() || !pid_text.bytes().all(|b| b.is_ascii_digit()) {
                return Err(());
            }
            let pid = pid_text.parse::<i32>().map_err(|_| ())?;
            Ok((pid, host.to_owned(), "running".to_owned()))
        } else {
            let doc: Value = serde_json::from_str(&content).map_err(|_| ())?;
            let obj = doc.as_object().ok_or(())?;
            let pid = obj.get("pid").and_then(Value::as_i64).and_then(|v| i32::try_from(v).ok()).ok_or(())?;
            let host = obj.get("host").and_then(Value::as_str).unwrap_or("").to_owned();
            let status = obj
                .get("status")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("unknown")
                .to_owned();
            Ok((pid, host, status))
        }
    })();

    let Ok((pid, host, mut status)) = parsed else {
        return json!({
            "kind": kind,
            "path": file_name,
            "present": true,
            "active": true,
            "pid": Value::Null,
            "host": Value::Null,
            "status": "unverifiable",
        });
    };

    let host_json = if host.is_empty() { Value::Null } else { Value::String(host.clone()) };
    let mut active = false;
    if status == "running" {
        if !host.is_empty() && host != hostname() {
            active = true;
            status = "running_foreign_host".to_owned();
        } else if pid_is_alive(pid) {
            active = true;
        } else {
            status = "stale".to_owned();
        }
    }
    json!({
        "kind": kind,
        "path": file_name,
        "present": true,
        "active": active,
        "pid": pid,
        "host": host_json,
        "status": status,
    })
}

/// `storagectl cutover-check` (`lib/storage/storage_boundary.py::cutover_report`).
pub fn cutover_check(project_root: &Path) -> Result<Value, StorageError> {
    let root: PathBuf = fs::canonicalize(project_root).unwrap_or_else(|_| project_root.to_path_buf());
    let mut all_violations: BTreeSet<Violation> = BTreeSet::new();
    for relative in list_source_python_files(&root) {
        let full = root.join(&relative);
        for v in scan_python_file(&full, &relative) {
            all_violations.insert(v);
        }
    }
    let files: BTreeSet<String> = all_violations.iter().map(|v| v.path.clone()).collect();
    let files_vec: Vec<String> = files.into_iter().collect();
    let violations_json: Vec<Value> = all_violations
        .iter()
        .map(|v| json!({"path": v.path, "line": v.line, "capability": v.capability}))
        .collect();
    let static_ready = all_violations.is_empty();
    let static_boundary = json!({
        "ready": static_ready,
        "violation_count": violations_json.len(),
        "file_count": files_vec.len(),
        "files": files_vec,
        "violations": violations_json,
    });

    let data_dir = root.join("data");
    let owners = vec![
        owner_record(&data_dir.join(".server.lock"), "web"),
        owner_record(&data_dir.join(".storage-sidecar-lease.json"), "sidecar"),
    ];
    let quiescent = !owners.iter().any(|o| o["active"].as_bool().unwrap_or(false));
    Ok(json!({
        "ready": static_ready && quiescent,
        "static_boundary": static_boundary,
        "ownership": {
            "quiescent": quiescent,
            "owners": owners,
        },
    }))
}
