//! Domain 9: Runtime, workspace delivery, streaming tool execution,
//! background command helpers, control transport validation, persistence store
//! compaction payload assembly, external runtime bridge, child invocation
//! policies, image-gen helpers, wait interruption, chat entry, and native
//! policy codecs.
//!
//! Pure-Rust domain implementations — zero I/O, zero `unsafe`, zero Python
//! callbacks, MSRV 1.85 compatible.

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

use crate::error::{RpcError, RpcResult};
use regex::Regex;

// ═══════════════════════════════════════════════════════════════════════════════
//  Shared Pure Helpers
// ═══════════════════════════════════════════════════════════════════════════════

fn is_truthy(val: Option<&Value>) -> bool {
    match val {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

fn value_to_py_str(val: &Value) -> String {
    match val {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn val_str_or_empty(val: Option<&Value>) -> String {
    match val {
        None | Some(Value::Null) => String::new(),
        Some(Value::Bool(false)) => String::new(),
        Some(Value::Number(n)) if n.as_f64() == Some(0.0) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) if is_truthy(Some(other)) => value_to_py_str(other),
        _ => String::new(),
    }
}

fn as_strict_int(val: Option<&Value>) -> Option<i64> {
    match val {
        Some(Value::Number(n)) if !n.is_f64() || n.is_i64() || n.is_u64() => n.as_i64(),
        _ => None,
    }
}

fn as_strict_u64(val: Option<&Value>) -> Option<u64> {
    match val {
        Some(Value::Number(n)) if n.is_u64() => n.as_u64(),
        _ => None,
    }
}

fn as_int_like(val: Option<&Value>) -> Option<i64> {
    match val {
        Some(Value::Bool(b)) => Some(if *b { 1 } else { 0 }),
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f.trunc() as i64)),
        Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn as_finite_f64(val: Option<&Value>) -> Option<f64> {
    match val {
        Some(Value::Number(n)) => n.as_f64().filter(|f| f.is_finite()),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok().filter(|f| f.is_finite()),
        _ => None,
    }
}

fn take_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

fn py_round_digits(v: f64, digits: i32) -> f64 {
    let scale = 10_f64.powi(digits);
    let r = (v * scale).round_ties_even() / scale;
    if r == 0.0 {
        0.0
    } else {
        r
    }
}

fn format_commas(n: i64) -> String {
    let neg = n < 0;
    let digits = n.unsigned_abs().to_string();
    let bytes = digits.as_bytes();
    let mut out = String::with_capacity(bytes.len() + bytes.len() / 3 + 1);
    if neg {
        out.push('-');
    }
    for (i, &b) in bytes.iter().enumerate() {
        #[allow(clippy::manual_is_multiple_of)]
        if i > 0 && (bytes.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(b as char);
    }
    out
}

fn sort_json_keys(v: &Value) -> Value {
    match v {
        Value::Object(map) => {
            let mut btree: BTreeMap<&String, Value> = BTreeMap::new();
            for (k, val) in map {
                btree.insert(k, sort_json_keys(val));
            }
            let mut out = Map::with_capacity(btree.len());
            for (k, val) in btree {
                out.insert(k.clone(), val);
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(sort_json_keys).collect()),
        other => other.clone(),
    }
}

fn canonical_sorted_json(v: &Value) -> String {
    serde_json::to_string(&sort_json_keys(v)).unwrap_or_default()
}

fn string_set_from(val: Option<&Value>) -> HashSet<String> {
    val.and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// POSIX `shlex.quote` — exact byte parity with CPython `shlex.quote`.
pub fn shlex_quote(s: &str) -> String {
    if s.is_empty() {
        return "''".to_string();
    }
    let all_safe = s.bytes().all(|b| {
        b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'_' | b'@' | b'%' | b'+' | b'=' | b':' | b',' | b'.' | b'/' | b'-'
            )
    });
    if all_safe {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\"'\"'"))
    }
}

/// POSIX `shlex.split` (without comments, matching CPython `shlex.split(s)`).
pub fn shlex_split(s: &str) -> Result<Vec<String>, &'static str> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut chars = s.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch.is_whitespace() {
            if in_token {
                args.push(std::mem::take(&mut current));
                in_token = false;
            }
            continue;
        }
        in_token = true;
        match ch {
            '\'' => {
                let mut closed = false;
                for c in chars.by_ref() {
                    if c == '\'' {
                        closed = true;
                        break;
                    }
                    current.push(c);
                }
                if !closed {
                    return Err("No closing quotation");
                }
            }
            '"' => {
                let mut closed = false;
                while let Some(c) = chars.next() {
                    if c == '"' {
                        closed = true;
                        break;
                    }
                    if c == '\\' {
                        match chars.peek().copied() {
                            Some(esc @ ('"' | '\\' | '$' | '`' | '\n')) => {
                                chars.next();
                                if esc != '\n' {
                                    current.push(esc);
                                }
                            }
                            Some(_) => current.push('\\'),
                            None => return Err("No escaped character"),
                        }
                    } else {
                        current.push(c);
                    }
                }
                if !closed {
                    return Err("No closing quotation");
                }
            }
            '\\' => match chars.next() {
                Some('\n') => {}
                Some(esc) => current.push(esc),
                None => return Err("No escaped character"),
            },
            other => current.push(other),
        }
    }
    if in_token {
        args.push(current);
    }
    Ok(args)
}

/// Pure-Rust FIPS 180-4 SHA-1 (used strictly for RFC 4122 UUIDv5 namespace IDs).
fn sha1_digest(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    let mut w = [0u32; 80];
    for chunk in msg.chunks_exact(64) {
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h[0], h[1], h[2], h[3], h[4]);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDCu32),
                _ => (b ^ c ^ d, 0xCA62C1D6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    let mut out = [0u8; 20];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

/// RFC 4122 UUIDv5 with `uuid.NAMESPACE_URL` (`6ba7b811-9dad-11d1-80b4-00c04fd430c8`).
pub fn uuidv5_namespace_url(name: &str) -> String {
    const NAMESPACE_URL: [u8; 16] = [
        0x6b, 0xa7, 0xb8, 0x11, 0x9d, 0xad, 0x11, 0xd1, 0x80, 0xb4, 0x00, 0xc0, 0x4f, 0xd4, 0x30,
        0xc8,
    ];
    let mut buf = Vec::with_capacity(16 + name.len());
    buf.extend_from_slice(&NAMESPACE_URL);
    buf.extend_from_slice(name.as_bytes());
    let hash = sha1_digest(&buf);
    let mut b = [0u8; 16];
    b.copy_from_slice(&hash[..16]);
    b[6] = (b[6] & 0x0f) | 0x50; // version 5
    b[8] = (b[8] & 0x3f) | 0x80; // RFC 4122 variant
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
    )
}

fn path_join_str(root: &str, suffix: &Path) -> String {
    let base = Path::new(root);
    let joined: PathBuf = if suffix.as_os_str().is_empty() {
        base.to_path_buf()
    } else {
        base.join(suffix)
    };
    joined.to_string_lossy().into_owned()
}

fn posix_basename(path: &str) -> &str {
    match path.rsplit_once('/') {
        Some((_, base)) => base,
        None => path,
    }
}

fn path_first_normal_part(path: &Path) -> Option<String> {
    for c in path.components() {
        if let Component::Normal(s) = c {
            return Some(s.to_string_lossy().into_owned());
        }
    }
    None
}

// ═══════════════════════════════════════════════════════════════════════════════
//  1. persist_registry.py
// ═══════════════════════════════════════════════════════════════════════════════

const PERSIST_DESC_MAX: usize = 60;

fn re_persist_split() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(search|fetch|find)_(.+?)_(\d+)_(.+)$").unwrap())
}

fn re_persist_grep() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^grep_(.+)$").unwrap())
}

fn re_persist_default() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(get_conversation)_(.+)$").unwrap())
}

fn re_underscores() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"_+").unwrap())
}

pub fn truncate_persist_description(description: &str) -> String {
    let desc = description.trim();
    if desc.chars().count() > PERSIST_DESC_MAX {
        let mut s: String = desc.chars().take(PERSIST_DESC_MAX - 1).collect();
        s.push('…');
        s
    } else {
        desc.to_string()
    }
}

pub fn describe_persist_filename(name: &str) -> Option<(String, String)> {
    if name.is_empty() {
        return None;
    }
    let mut base = posix_basename(name);
    if let Some(stripped) = base.strip_suffix(".txt") {
        base = stripped;
    }
    if let Some(caps) = re_persist_split().captures(base) {
        let prefix = caps.get(1)?.as_str();
        let frag = caps.get(4)?.as_str();
        let tool = match prefix {
            "search" => "web_search",
            "grep" => "search_files",
            "fetch" => "fetch_url",
            "find" => "find_files",
            other => other,
        };
        let humanized = re_underscores().replace_all(frag, " ").trim().to_string();
        return Some((tool.to_string(), humanized));
    }
    if re_persist_grep().is_match(base) {
        return Some(("search_files".to_string(), String::new()));
    }
    if let Some(caps) = re_persist_default().captures(base) {
        return Some((caps.get(1)?.as_str().to_string(), String::new()));
    }
    None
}

pub fn persist_friendly_label(tool_name: &str, description: &str) -> String {
    let verb = match tool_name {
        "web_search" => "web search result".to_string(),
        "search_files" => "search matches".to_string(),
        "fetch_url" => "fetched page".to_string(),
        "find_files" => "find results".to_string(),
        "get_conversation" => "past conversation".to_string(),
        other => format!("{other} output"),
    };
    let desc = truncate_persist_description(description);
    if desc.is_empty() {
        return verb;
    }
    if matches!(tool_name, "search_files" | "fetch_url") {
        format!("{verb} — {desc}")
    } else {
        format!("{verb} — \"{desc}\"")
    }
}

// ═══════════════════════════════════════════════════════════════════════════════
//  2. workspace_delivery.py
// ═══════════════════════════════════════════════════════════════════════════════

pub fn work_result_summary(receipt: &Value) -> String {
    let Some(obj) = receipt.as_object() else {
        return String::new();
    };
    let rows: Vec<&Map<String, Value>> = obj
        .get("repositories")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_object).collect())
        .unwrap_or_default();
    let has_errors = is_truthy(obj.get("errors"));
    if rows.is_empty() && !has_errors {
        return String::new();
    }
    let mut status_set: BTreeSet<String> = BTreeSet::new();
    for row in &rows {
        let ds = val_str_or_empty(row.get("deliveryStatus"));
        let st = if !ds.is_empty() {
            ds
        } else {
            let s = val_str_or_empty(row.get("status"));
            if !s.is_empty() {
                s
            } else {
                "pending".to_string()
            }
        };
        status_set.insert(st);
    }
    let mut statuses = status_set.into_iter().collect::<Vec<_>>().join(", ");
    if has_errors {
        statuses = format!("{statuses}, error")
            .trim_matches(|c| c == ',' || c == ' ')
            .to_string();
    }
    let mut summary =
        format!("Workspace delivery: {statuses} (task outcome is not delivery confirmation).");
    if rows.iter().any(|row| {
        row.get("deliveryStatus").and_then(Value::as_str) == Some("delivered")
            && row.get("deliveryPublicationMode").and_then(Value::as_str) == Some("working_tree")
    }) {
        summary.push_str(
            " Changes are merged into the current workspace; Git commit history is independent.",
        );
    }
    let mut reason_set: BTreeSet<String> = BTreeSet::new();
    for row in &rows {
        if let Some(mode) = row.get("publicationMode").and_then(Value::as_object) {
            if is_truthy(mode.get("requested"))
                && !is_truthy(mode.get("eligible"))
                && is_truthy(mode.get("reason"))
            {
                let r = take_chars(&value_to_py_str(mode.get("reason").unwrap()), 500);
                reason_set.insert(r);
            }
        }
    }
    let reasons: Vec<String> = reason_set.into_iter().take(3).collect();
    if !reasons.is_empty() {
        let joined = take_chars(&reasons.join("; "), 500);
        summary.push_str(&format!(" Publication mode: isolated-task ({joined})."));
    }
    summary
}

pub fn canonical_work_path(local_path: &str, project_path: &str, repositories: &[Value]) -> String {
    let target = Path::new(local_path);
    for row in repositories {
        let Some(obj) = row.as_object() else {
            continue;
        };
        let ws = obj
            .get("workspacePath")
            .and_then(Value::as_str)
            .unwrap_or("");
        let canon = obj
            .get("canonicalRoot")
            .and_then(Value::as_str)
            .unwrap_or("");
        if (!ws.is_empty() && target.strip_prefix(ws).is_ok())
            || (!canon.is_empty() && target.strip_prefix(canon).is_ok())
        {
            return canon.to_string();
        }
    }
    project_path.to_string()
}

pub fn execution_root_snapshot(policy: &Map<String, Value>, repositories: &[Value]) -> Vec<Value> {
    let primary_path = policy
        .get("primaryPath")
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut repos: Vec<(&str, &str)> = repositories
        .iter()
        .filter_map(|r| {
            let obj = r.as_object()?;
            let ws = obj.get("workspacePath")?.as_str()?;
            let canon = obj.get("canonicalRoot")?.as_str()?;
            Some((ws, canon))
        })
        .collect();
    repos.sort_by_key(|a| std::cmp::Reverse(a.0.len()));

    let mut out = Vec::new();
    if let Some(roots) = policy.get("roots").and_then(Value::as_object) {
        for (label, state_val) in roots {
            let Some(state) = state_val.as_object() else {
                continue;
            };
            let path = state.get("path").and_then(Value::as_str).unwrap_or("");
            let mut canonical = path.to_string();
            for &(ws, canon) in &repos {
                if let Ok(suffix) = Path::new(path).strip_prefix(ws) {
                    canonical = path_join_str(canon, suffix);
                    break;
                }
            }
            let access = state.get("access").and_then(Value::as_str).unwrap_or("rw");
            out.push(json!({
                "label": label,
                "path": path,
                "canonicalPath": canonical,
                "access": access,
                "primary": path == primary_path,
            }));
        }
    }
    out
}

pub fn announce_restored_checkout_text(workspace: &str, restored: &Map<String, Value>) -> String {
    let sha = restored
        .get("sourceSha")
        .and_then(Value::as_str)
        .unwrap_or("");
    let head = restored.get("head").and_then(Value::as_str).unwrap_or("");
    let source = restored.get("source").and_then(Value::as_str).unwrap_or("");
    let source_desc = match source {
        "wip" => "its work in progress, saved when the task last settled or paused",
        "checkpoint" => "its last checkpoint",
        "input" => "its input snapshot (no work of the task had been saved)",
        other => other,
    };
    let mut text = format!(
        "[Workspace restored] The checkout of this task, {workspace}, was missing, so Tofu \
         rebuilt it at the same path from {source_desc}: commit {} on HEAD {}. \
         Tracked and untracked files are as they were saved. Edits made after that save, \
         files Git ignores (build outputs, caches, installed dependencies) and file-history \
         undo from before the restore are not in it; rerun any build or install your next steps need.",
        take_chars(sha, 12),
        take_chars(head, 12),
    );
    if let Some(lost) = restored
        .get("lostHead")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        text.push_str(&format!(
            " Commits the lost checkout made after that save are kept at {}.",
            take_chars(lost, 12)
        ));
    }
    text
}

pub fn checkpoint_roots_without_workspaces_filter(
    paths_info: &[Value],
    receipt: &Value,
) -> Vec<String> {
    let Some(obj) = receipt.as_object() else {
        return paths_info
            .iter()
            .filter_map(|p| p.get("path").and_then(Value::as_str).map(str::to_string))
            .collect();
    };
    if is_truthy(obj.get("errors")) || obj.get("status").and_then(Value::as_str) == Some("error") {
        return Vec::new();
    }
    let rows: Vec<&Map<String, Value>> = obj
        .get("repositories")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_object).collect())
        .unwrap_or_default();
    let mut isolated: HashSet<String> = HashSet::new();
    let mut delivered: HashSet<String> = HashSet::new();
    let mut bindings: HashMap<String, String> = HashMap::new();
    for row in &rows {
        let Some(canon) = row.get("canonicalRoot").and_then(Value::as_str) else {
            continue;
        };
        isolated.insert(canon.to_string());
        if row.get("deliveryStatus").and_then(Value::as_str) == Some("delivered")
            && row.get("deliveryPublicationMode").and_then(Value::as_str) == Some("working_tree")
        {
            delivered.insert(canon.to_string());
        }
        bindings.insert(canon.to_string(), canon.to_string());
        if let Some(ws) = row.get("workspacePath").and_then(Value::as_str) {
            bindings.insert(ws.to_string(), canon.to_string());
        }
    }
    let mut seen: HashSet<String> = HashSet::new();
    let mut result = Vec::new();
    for item in paths_info {
        let Some(m) = item.as_object() else {
            continue;
        };
        let path = m.get("path").and_then(Value::as_str).unwrap_or("");
        let local = m.get("local").and_then(Value::as_str).unwrap_or("");
        let fallback_canon = m.get("checkoutCanonical").and_then(Value::as_str);
        let canonical = bindings.get(local).map(String::as_str).or(fallback_canon);
        let chosen = match canonical {
            Some(c) if delivered.contains(c) => Some(c.to_string()),
            Some(c) if !isolated.contains(c) => Some(path.to_string()),
            None => Some(path.to_string()),
            _ => None,
        };
        if let Some(val) = chosen {
            if seen.insert(val.clone()) {
                result.push(val);
            }
        }
    }
    result
}

fn re_verifier_shell_meta() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[\r\n$`;&|<>]").unwrap())
}

fn re_verifier_secret_flag() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^--?(?:api[-_]?key|token|password|secret|authorization)(?:=|$)").unwrap()
    })
}

fn re_verifier_python() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^python(?:3(?:\.[0-9]+)?)?$").unwrap())
}

fn re_verifier_npm_script() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(?:test|check|build|typecheck)(?:$|[:_-])").unwrap())
}

/// Pure-Rust verifier command parser & validator (split into stage 1: parse/classify
/// before `realpath(cwd)` and stage 2: rebase against matched workspace).
pub fn parse_verifier_command(
    command_in: &str,
    cwd_in: &str,
    metadata: &Map<String, Value>,
) -> Value {
    let mut command = command_in;
    let mut cd_subdir: Option<String> = None;
    // Match leading `cd <plain-dir> && ` without lookahead (standard regex crate doesn't have lookahead)
    if let Some(rest) = command.strip_prefix("cd") {
        let trimmed = rest.trim_start_matches(|c: char| c.is_ascii_whitespace());
        if trimmed.len() < rest.len() {
            // Find end of first operand
            let end = trimmed
                .find(|c: char| {
                    c.is_ascii_whitespace()
                        || matches!(
                            c,
                            ';' | '&' | '|' | '<' | '>' | '$' | '`' | '\'' | '"' | '\\'
                        )
                })
                .unwrap_or(trimmed.len());
            let dir = &trimmed[..end];
            if !dir.is_empty() && !dir.starts_with('-') && !dir.starts_with('~') {
                let after_dir =
                    trimmed[end..].trim_start_matches(|c: char| c.is_ascii_whitespace());
                if let Some(after_and) = after_dir.strip_prefix("&&") {
                    let after_ws = after_and.trim_start_matches(|c: char| c.is_ascii_whitespace());
                    cd_subdir = Some(dir.to_string());
                    command = after_ws;
                }
            }
        }
    }
    let exit_ok = match metadata.get("exitCode") {
        Some(Value::Number(n)) => n.as_i64() == Some(0) && !n.is_f64(),
        Some(Value::String(s)) => s == "0",
        _ => false,
    };
    if !exit_ok
        || is_truthy(metadata.get("timedOut"))
        || is_truthy(metadata.get("backgrounded"))
        || command.chars().count() > 2000
        || re_verifier_shell_meta().is_match(command)
    {
        return Value::Null;
    }
    let Ok(argv) = shlex_split(command) else {
        return Value::Null;
    };
    if argv.is_empty()
        || argv.len() > 128
        || argv
            .iter()
            .any(|arg| re_verifier_secret_flag().is_match(arg))
    {
        return Value::Null;
    }
    if argv.iter().any(|arg| {
        arg.contains("{workspace}") || arg.contains("{base}") || arg.contains("{target}")
    }) {
        return Value::Null;
    }
    let executable = Path::new(&argv[0])
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    let declared = matches!(executable, "pytest" | "py.test")
        || (re_verifier_python().is_match(executable)
            && argv.len() >= 3
            && argv[1] == "-m"
            && matches!(argv[2].as_str(), "pytest" | "unittest"))
        || (matches!(executable, "npm" | "pnpm" | "yarn")
            && argv.len() > 1
            && (argv[1] == "test"
                || (argv[1] == "run"
                    && argv.len() > 2
                    && re_verifier_npm_script().is_match(&argv[2]))))
        || (executable == "cargo" && argv.get(1).map(String::as_str) == Some("test"))
        || (executable == "node"
            && argv.len() > 1
            && (argv[1] == "--test"
                || (argv[1].starts_with("tests/")
                    && matches!(
                        Path::new(&argv[1]).extension().and_then(|e| e.to_str()),
                        Some("js" | "mjs" | "cjs")
                    ))));
    if !declared {
        return Value::Null;
    }
    let effective_cwd = match cd_subdir {
        Some(sub) => path_join_str(cwd_in, Path::new(&sub)),
        None => cwd_in.to_string(),
    };
    json!({
        "argv": argv,
        "cwd": effective_cwd,
    })
}

pub fn build_worker_verification_entry(
    argv: &[String],
    resolved_cwd: &str,
    repositories: &[Value],
    task_id: &str,
    owner_user_id: i64,
) -> Value {
    let cwd_path = Path::new(resolved_cwd);
    for (idx, row) in repositories.iter().enumerate() {
        let Some(ws) = row.get("workspacePath").and_then(Value::as_str) else {
            continue;
        };
        let Ok(rel) = cwd_path.strip_prefix(ws) else {
            continue;
        };
        let ws_slash = format!("{ws}/");
        let eq_ws_slash = format!("={ws}/");
        let rebased: Vec<String> = argv
            .iter()
            .map(|arg| {
                if arg == ws || arg.starts_with(&ws_slash) {
                    format!("{{workspace}}{}", &arg[ws.len()..])
                } else {
                    arg.replacen(&eq_ws_slash, "={workspace}/", 1)
                }
            })
            .collect();
        let cmd_str = rebased
            .iter()
            .map(|a| shlex_quote(a))
            .collect::<Vec<_>>()
            .join(" ");
        let rel_str = if rel.as_os_str().is_empty() {
            ".".to_string()
        } else {
            rel.to_string_lossy().into_owned()
        };
        let verification = json!({
            "command": cmd_str,
            "directory": rel_str,
            "taskId": task_id,
            "ownerUserId": owner_user_id,
        });
        let unchanged = row.get("verification") == Some(&verification);
        return json!({
            "index": idx,
            "verification": verification,
            "unchanged": unchanged,
        });
    }
    Value::Null
}

pub fn normalize_settlement_receipt(
    row_in: &Map<String, Value>,
    raw_result: &Value,
) -> RpcResult<Value> {
    let Some(res_obj) = raw_result.as_object() else {
        return Err(RpcError::custom(
            "WorkspaceBindingError",
            "Registered workspace settlement returned no receipt",
        ));
    };
    let effective = res_obj
        .get("delivery")
        .filter(|v| is_truthy(Some(v)))
        .unwrap_or(raw_result);
    let Some(eff_obj) = effective.as_object() else {
        return Err(RpcError::custom(
            "WorkspaceBindingError",
            "Registered workspace settlement returned incomplete receipt",
        ));
    };
    let state_or_status = eff_obj
        .get("state")
        .filter(|v| is_truthy(Some(v)))
        .or_else(|| eff_obj.get("status").filter(|v| is_truthy(Some(v))));
    let Some(delivery_status_val) = state_or_status else {
        return Err(RpcError::custom(
            "WorkspaceBindingError",
            "Registered workspace settlement returned incomplete receipt",
        ));
    };
    let mut row = row_in.clone();
    row.insert(
        "status".to_string(),
        Value::String("intent_recorded".to_string()),
    );
    row.insert(
        "deliveryStatus".to_string(),
        Value::String(take_chars(&value_to_py_str(delivery_status_val), 500)),
    );
    for &key in &[
        "status",
        "deliveryStatus",
        "checkpointSha",
        "candidateSha",
        "stableSha",
        "targetSha",
        "sourceSha",
        "phase",
        "reason",
        "error",
        "detail",
    ] {
        if let Some(val) = eff_obj.get(key) {
            row.insert(
                key.to_string(),
                Value::String(take_chars(&value_to_py_str(val), 500)),
            );
        }
    }
    if eff_obj.get("publicationMode").and_then(Value::as_str) == Some("working_tree") {
        row.insert(
            "deliveryPublicationMode".to_string(),
            Value::String("working_tree".to_string()),
        );
    }
    Ok(Value::Object(row))
}

pub fn map_absolute_workspace_path(
    value: &str,
    resolved_target: &str,
    rows: &[Value],
    forbidden_roots: &HashSet<String>,
) -> String {
    let target = Path::new(resolved_target);
    let mut sorted_rows: Vec<(&str, &str)> = rows
        .iter()
        .filter_map(|r| {
            let obj = r.as_object()?;
            let canon = obj.get("canonicalRoot")?.as_str()?;
            let ws = obj.get("workspacePath")?.as_str()?;
            Some((canon, ws))
        })
        .collect();
    if sorted_rows
        .iter()
        .any(|&(_, ws)| target.strip_prefix(ws).is_ok())
    {
        return value.to_string();
    }
    sorted_rows.sort_by_key(|a| std::cmp::Reverse(a.0.len()));
    for (canon, ws) in sorted_rows {
        if let Ok(suffix) = target.strip_prefix(canon) {
            if let Some(first) = path_first_normal_part(suffix) {
                if forbidden_roots.contains(&first) {
                    return value.to_string();
                }
            }
            return path_join_str(ws, suffix);
        }
    }
    value.to_string()
}

pub fn map_namespaced_workspace_path(
    value: &str,
    roots: &Map<String, Value>,
    rows: &[Value],
    forbidden_roots: &HashSet<String>,
) -> RpcResult<String> {
    let Some((label, relative)) = value.split_once(':') else {
        return Ok(value.to_string());
    };
    let label_lower = label.to_ascii_lowercase();
    let rel_stripped = relative.trim_start_matches('/');
    let rel_first = path_first_normal_part(Path::new(relative));
    for (name, state_val) in roots {
        if name.to_ascii_lowercase() == label_lower {
            let root_path = state_val
                .as_object()
                .and_then(|s| s.get("path"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if let Some(ref first) = rel_first {
                if forbidden_roots.contains(first) {
                    for row in rows {
                        if row.get("workspacePath").and_then(Value::as_str) == Some(root_path) {
                            if let Some(canon) = row.get("canonicalRoot").and_then(Value::as_str) {
                                return Ok(path_join_str(canon, Path::new(rel_stripped)));
                            }
                        }
                    }
                }
            }
            return Ok(path_join_str(root_path, Path::new(rel_stripped)));
        }
    }
    let candidates: Vec<&str> = rows
        .iter()
        .filter_map(|row| {
            let canon = row.get("canonicalRoot")?.as_str()?;
            let base = Path::new(canon).file_name()?.to_str()?;
            if base.to_ascii_lowercase() == label_lower {
                row.get("workspacePath")?.as_str()
            } else {
                None
            }
        })
        .collect();
    if candidates.len() > 1 {
        return Err(RpcError::custom(
            "UnknownWorkspaceRootError",
            format!("Ambiguous workspace root alias: {label}"),
        ));
    }
    if candidates.len() == 1 {
        return Ok(path_join_str(candidates[0], Path::new(rel_stripped)));
    }
    Ok(value.to_string())
}

// ═══════════════════════════════════════════════════════════════════════════════
//  3. streaming_tool_executor.py
// ═══════════════════════════════════════════════════════════════════════════════

pub fn stream_occurrence_signature(
    tool_call: &Value,
    caller_authority: &Value,
    caller_error: bool,
) -> Value {
    if caller_error {
        return Value::Null;
    }
    let Some(obj) = tool_call.as_object() else {
        return Value::Null;
    };
    let Some(func) = obj.get("function").and_then(Value::as_object) else {
        return Value::Null;
    };
    let Some(name) = func
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return Value::Null;
    };
    let Some(arguments) = func.get("arguments").and_then(Value::as_str) else {
        return Value::Null;
    };
    let canonical_args = if arguments.trim().is_empty() {
        "{}".to_string()
    } else {
        match serde_json::from_str::<Value>(arguments) {
            Ok(parsed) => canonical_sorted_json(&parsed),
            Err(_) => format!("raw:{arguments}"),
        }
    };
    json!([name, canonical_args, caller_authority])
}

pub fn has_executable_target(
    fn_name: &str,
    fn_args: &Map<String, Value>,
    local_file_fetch: bool,
    rewrite_filter: bool,
) -> bool {
    if fn_name == "fetch_url" {
        if local_file_fetch || is_truthy(fn_args.get("extract")) || rewrite_filter {
            return false;
        }
        if let Some(urls) = fn_args.get("urls").and_then(Value::as_array) {
            if urls.iter().any(|s| match s {
                Value::Object(m) => is_truthy(m.get("url")),
                Value::String(st) => !st.trim().is_empty(),
                _ => false,
            }) {
                return true;
            }
        }
        return fn_args
            .get("url")
            .and_then(Value::as_str)
            .is_some_and(|u| !u.trim().is_empty());
    }
    if fn_name == "web_search" {
        if let Some(queries) = fn_args.get("queries").and_then(Value::as_array) {
            if queries.iter().any(|s| match s {
                Value::Object(m) => is_truthy(m.get("query")),
                Value::String(st) => !st.trim().is_empty(),
                _ => false,
            }) {
                return true;
            }
        }
        return fn_args
            .get("query")
            .and_then(Value::as_str)
            .is_some_and(|q| !q.trim().is_empty());
    }
    true
}

pub fn normalize_image_result(content: &Value) -> Value {
    let Some(obj) = content.as_object() else {
        return content.clone();
    };
    if is_truthy(obj.get("__screenshot__")) {
        return content.clone();
    }
    if let Some(images) = obj
        .get("__batch_images__")
        .filter(|v| is_truthy(Some(v)))
        .and_then(Value::as_object)
    {
        let text = obj
            .get("_text_content")
            .and_then(Value::as_str)
            .unwrap_or("");
        let img_list: Vec<Value> = images
            .values()
            .filter(|v| {
                v.as_object()
                    .is_some_and(|m| is_truthy(m.get("__screenshot__")))
            })
            .cloned()
            .collect();
        if let Some(first) = img_list.first().and_then(Value::as_object) {
            let mut first_img = first.clone();
            if !text.is_empty() && !is_truthy(first_img.get("_text_fallback")) {
                first_img.insert(
                    "_text_fallback".to_string(),
                    Value::String(text.to_string()),
                );
            }
            if img_list.len() > 1 {
                first_img.insert("images".to_string(), Value::Array(img_list));
            }
            return Value::Object(first_img);
        }
    }
    content.clone()
}

pub fn extract_web_search_batch_specs(fn_args: &Map<String, Value>) -> Value {
    let batch_vertical = fn_args
        .get("vertical")
        .cloned()
        .unwrap_or_else(|| Value::String("auto".to_string()));
    let raw_depth = val_str_or_empty(fn_args.get("depth"))
        .trim()
        .to_ascii_lowercase();
    let batch_depth = if matches!(raw_depth.as_str(), "scan" | "deep") {
        raw_depth
    } else {
        "standard".to_string()
    };
    let batch_freshness = fn_args
        .get("freshness")
        .cloned()
        .unwrap_or_else(|| Value::String(String::new()));
    let mut specs = Vec::new();
    if let Some(queries) = fn_args.get("queries").and_then(Value::as_array) {
        for s in queries {
            if let Some(m) = s.as_object() {
                if let Some(q) = m.get("query").and_then(Value::as_str) {
                    let q_trimmed = q.trim();
                    if !q_trimmed.is_empty() {
                        let item_d_raw =
                            val_str_or_empty(m.get("depth").filter(|v| is_truthy(Some(v))))
                                .trim()
                                .to_ascii_lowercase();
                        let item_d = if item_d_raw.is_empty() {
                            batch_depth.clone()
                        } else if matches!(item_d_raw.as_str(), "scan" | "deep") {
                            item_d_raw
                        } else {
                            "standard".to_string()
                        };
                        let fresh = m
                            .get("freshness")
                            .filter(|v| is_truthy(Some(v)))
                            .cloned()
                            .unwrap_or_else(|| batch_freshness.clone());
                        let vert = m
                            .get("vertical")
                            .filter(|v| is_truthy(Some(v)))
                            .cloned()
                            .unwrap_or_else(|| batch_vertical.clone());
                        specs.push(json!([q_trimmed, fresh, vert, item_d]));
                    }
                }
            } else if let Some(st) = s.as_str() {
                let q_trimmed = st.trim();
                if !q_trimmed.is_empty() {
                    specs.push(json!([
                        q_trimmed,
                        batch_freshness,
                        batch_vertical,
                        batch_depth
                    ]));
                }
            }
        }
    }
    json!({
        "batch_depth": batch_depth,
        "specs": specs,
    })
}

pub fn extract_fetch_url_targets(fn_args: &Map<String, Value>) -> Vec<Value> {
    let mut out = Vec::new();
    if let Some(urls) = fn_args.get("urls").and_then(Value::as_array) {
        for s in urls {
            if let Some(m) = s.as_object() {
                if let Some(u) = m.get("url").filter(|v| is_truthy(Some(v))) {
                    out.push(u.clone());
                }
            } else if let Some(st) = s.as_str() {
                if !st.trim().is_empty() {
                    out.push(Value::String(st.to_string()));
                }
            }
        }
    }
    out
}

pub fn build_superseded_round_meta(
    tool_name: &str,
    query: &str,
    floor_retry_adopted: bool,
) -> Value {
    let tn = if tool_name.is_empty() {
        "tool"
    } else {
        tool_name
    };
    let q = if query.is_empty() { tn } else { query };
    let snippet = if floor_retry_adopted {
        "Superseded — an identical-body resend recovered a cheaper cache read and its response was adopted, so this earlier call was dropped."
    } else {
        "Superseded — the stream reconnected and re-issued this call."
    };
    json!({
        "toolName": tn,
        "title": q,
        "snippet": snippet,
        "source": "Interrupted",
        "fetched": false,
        "fetchedChars": 0,
        "badge": "superseded",
        "interrupted": true,
    })
}

pub fn format_fetch_content_part(
    url: &str,
    page_content: &str,
    filtered_chars: i64,
    browser_status_unknown: bool,
) -> String {
    let note = if browser_status_unknown {
        " [HTTP status unknown: the browser did not report the final document status; content is unverified.]"
    } else {
        ""
    };
    format!(
        "Content from {url} ({} chars):\n\n{page_content}{note}",
        format_commas(filtered_chars)
    )
}

// ═══════════════════════════════════════════════════════════════════════════════
//  4. background_commands.py
// ═══════════════════════════════════════════════════════════════════════════════

pub fn is_background_command_id(val: &Value) -> bool {
    let Some(s) = val.as_str() else {
        return false;
    };
    s.len() == 15
        && s.starts_with("bg_")
        && s[3..]
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn build_command_snapshot(
    command_id: &str,
    state: &Map<String, Value>,
    conv_id: &str,
    launch_task_id: &str,
    finished: bool,
    now: f64,
) -> Value {
    let started_at = as_finite_f64(state.get("started_at")).unwrap_or(0.0);
    let end_ts = as_finite_f64(state.get("finished_at"))
        .filter(|&v| v != 0.0)
        .unwrap_or(now);
    json!({
        "command_id": command_id,
        "command": state.get("command").cloned().unwrap_or(Value::Null),
        "conv_id": conv_id,
        "launch_task_id": launch_task_id,
        "status": if finished { "completed" } else { "running" },
        "result": if finished { state.get("result").cloned().unwrap_or(Value::Null) } else { Value::Null },
        "error": state.get("error").cloned().unwrap_or(Value::Null),
        "started_at": state.get("started_at").cloned().unwrap_or(Value::Null),
        "delivery_status": state.get("delivery_status").cloned().unwrap_or(Value::Null),
        "elapsed_s": py_round_digits(end_ts - started_at, 1),
    })
}

pub fn wrap_for_record(
    command: &str,
    stdout_path: &str,
    stderr_path: &str,
    exit_path: &str,
) -> String {
    format!(
        "( {command}\n) > {} 2> {}; printf %s \"$?\" > {}",
        shlex_quote(stdout_path),
        shlex_quote(stderr_path),
        shlex_quote(exit_path),
    )
}

pub fn extract_runner_observation(result: &str, status: &Value) -> Value {
    let Some(st) = status.as_object() else {
        return Value::Null;
    };
    if is_truthy(st.get("timedOut")) || is_truthy(st.get("interrupted")) {
        return Value::Null;
    }
    let Some((header, rest)) = result.split_once('\n') else {
        return Value::Null;
    };
    if !header.starts_with("$ ") {
        return Value::Null;
    }
    let body = match rest.rfind("\n[exit code:") {
        Some(idx) => rest[..idx].trim(),
        None => rest.trim(),
    };
    json!([body, st.get("exitCode").cloned().unwrap_or(Value::Null)])
}

pub fn select_prune_finished_ids(entries: &[Value], capacity: usize) -> Vec<String> {
    let mut finished: Vec<(f64, String)> = entries
        .iter()
        .filter_map(|e| {
            let m = e.as_object()?;
            let cid = m.get("command_id")?.as_str()?;
            let done = m.get("done").and_then(Value::as_bool).unwrap_or(false);
            let ds = m
                .get("delivery_status")
                .and_then(Value::as_str)
                .unwrap_or("");
            if done && matches!(ds, "queued" | "not_applicable" | "undeliverable") {
                let finished_at = as_finite_f64(m.get("finished_at")).unwrap_or(0.0);
                Some((finished_at, cid.to_string()))
            } else {
                None
            }
        })
        .collect();
    if finished.len() <= capacity {
        return Vec::new();
    }
    let excess = finished.len() - capacity;
    finished.sort_by(|a, b| a.0.total_cmp(&b.0));
    finished
        .into_iter()
        .take(excess)
        .map(|(_, id)| id)
        .collect()
}

pub fn compute_delivery_retry_backoff(prev_attempts: i64, now_mono: f64) -> Value {
    let attempts = (prev_attempts + 1).clamp(1, 9);
    let delay = 2_f64.powi(attempts as i32).min(300.0);
    json!({
        "attempts": attempts,
        "retry_at": now_mono + delay,
    })
}

pub fn withheld_redaction_message(kind: &str, detail: &str) -> String {
    if kind == "unrecorded" {
        "Output withheld (credential_record_missing): this record does not say \
         which vault credentials the command received, so its output cannot be \
         scrubbed of their values. The exit status is kept; inspect the \
         command's effects instead of its output"
            .to_string()
    } else {
        format!(
            "Output withheld (credential_unresolvable): {detail} after \
             this command started, so its output cannot be scrubbed of the \
             value it received. The exit status is kept; inspect the command's \
             effects instead of its output"
        )
    }
}

// ═══════════════════════════════════════════════════════════════════════════════
//  5. command_control_transport.py
// ═══════════════════════════════════════════════════════════════════════════════

fn re_sha256_hex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[0-9a-f]{64}$").unwrap())
}

pub fn valid_histogram(row: &Value) -> bool {
    let Some(obj) = row.as_object() else {
        return false;
    };
    if obj.len() != 5
        || !obj.contains_key("labels")
        || !obj.contains_key("buckets")
        || !obj.contains_key("counts")
        || !obj.contains_key("sum")
        || !obj.contains_key("count")
    {
        return false;
    }
    let Some(labels) = obj.get("labels").and_then(Value::as_object) else {
        return false;
    };
    if !labels.values().all(Value::is_string) {
        return false;
    }
    let Some(buckets) = obj.get("buckets").and_then(Value::as_array) else {
        return false;
    };
    let Some(counts) = obj.get("counts").and_then(Value::as_array) else {
        return false;
    };
    if buckets.len() != counts.len() {
        return false;
    }
    if !buckets.iter().all(Value::is_number) {
        return false;
    }
    if !counts
        .iter()
        .all(|c| as_strict_int(Some(c)).is_some_and(|v| v >= 0))
    {
        return false;
    }
    if !as_strict_int(obj.get("count")).is_some_and(|v| v >= 0) {
        return false;
    }
    obj.get("sum").is_some_and(Value::is_number)
}

pub fn valid_control_result(
    method: &str,
    result: &Value,
    owner_methods: &HashSet<String>,
    manual_detect_result_fields: &HashSet<String>,
    manual_detect_result_max: usize,
) -> bool {
    if method == "manual_detect" {
        let Some(obj) = result.as_object() else {
            return false;
        };
        let keys: HashSet<String> = obj.keys().cloned().collect();
        return keys == *manual_detect_result_fields
            && obj
                .get("success")
                .is_some_and(|v| v.is_null() || v.is_boolean())
            && obj
                .get("result")
                .and_then(Value::as_str)
                .is_some_and(|s| s.chars().count() <= manual_detect_result_max);
    }
    if method == "task_view" {
        if result.is_null() {
            return true;
        }
        let Some(obj) = result.as_object() else {
            return false;
        };
        return obj.len() == 2
            && obj.get("task").is_some_and(Value::is_object)
            && obj
                .get("workUnit")
                .is_some_and(|v| v.is_null() || v.is_object());
    }
    if method == "retained_source_fingerprint" {
        let Some(obj) = result.as_object() else {
            return false;
        };
        return obj.len() == 2
            && obj
                .get("sourceSha256")
                .and_then(Value::as_str)
                .is_some_and(|s| re_sha256_hex().is_match(s))
            && as_strict_int(obj.get("sourceFiles")).is_some_and(|v| v >= 0);
    }
    if method == "storage_rpc_metrics" {
        let Some(obj) = result.as_object() else {
            return false;
        };
        return obj.len() == 1
            && obj
                .get("histograms")
                .and_then(Value::as_array)
                .is_some_and(|a| a.iter().all(valid_histogram));
    }
    if method == "swarm_status" {
        if result.is_null() {
            return true;
        }
        let Some(obj) = result.as_object() else {
            return false;
        };
        if obj.get("known") != Some(&Value::Bool(true))
            || !obj.get("active").is_some_and(Value::is_boolean)
        {
            return false;
        }
        for name in ["terminated", "awaitingContinue"] {
            if let Some(v) = obj.get(name) {
                if !v.is_boolean() {
                    return false;
                }
            }
        }
        let agents_ok = match obj.get("agents") {
            None => true,
            Some(Value::Array(arr)) => arr.iter().all(Value::is_object),
            _ => false,
        };
        return agents_ok;
    }
    if method == "mcp_reconcile" {
        return result
            .as_object()
            .is_some_and(|o| o.len() == 1 && o.get("scheduled").is_some_and(Value::is_boolean));
    }
    if method == "device_policy_reconcile" {
        return result
            .as_object()
            .is_some_and(|o| o.len() == 1 && o.get("applied").is_some_and(Value::is_boolean));
    }
    if method == "channel_outbox_wake" {
        return result
            .as_object()
            .is_some_and(|o| o.len() == 1 && o.get("woken").is_some_and(Value::is_boolean));
    }
    if method == "channel_outbox_state" {
        return result.as_object().is_some_and(|o| {
            o.len() == 1
                && o.get("channels")
                    .and_then(Value::as_array)
                    .is_some_and(|a| a.iter().all(|c| c.as_str().is_some_and(|s| !s.is_empty())))
        });
    }
    if owner_methods.contains(method) {
        let Some(obj) = result.as_object() else {
            return false;
        };
        return obj.len() == 2
            && obj
                .get("swarms")
                .and_then(Value::as_array)
                .is_some_and(|a| a.iter().all(Value::is_object))
            && obj
                .get("backgroundCommands")
                .and_then(Value::as_array)
                .is_some_and(|a| a.iter().all(Value::is_object));
    }
    if result.is_null() {
        return true;
    }
    let (key, optional): (&str, &[&str]) = match method {
        "interrupt" => ("interrupted", &["reason", "pid"]),
        "background" => ("backgrounded", &["reason"]),
        "swarm_abort" => ("aborted", &["reason"]),
        "swarm_agent_stop" => ("stopped", &["reason", "status"]),
        "task_abort" => ("aborting", &["status"]),
        "guidance_answer" => ("resolved", &[]),
        _ => return false,
    };
    let Some(obj) = result.as_object() else {
        return false;
    };
    let Some(flag) = obj.get(key).and_then(Value::as_bool) else {
        return false;
    };
    for k in obj.keys() {
        if k != key && !optional.contains(&k.as_str()) {
            return false;
        }
    }
    for &opt in optional {
        if opt != "pid" {
            if let Some(v) = obj.get(opt) {
                if !v.is_string() {
                    return false;
                }
            }
        }
    }
    if method != "interrupt" {
        return true;
    }
    if flag {
        as_strict_int(obj.get("pid")).is_some_and(|p| p > 0)
    } else {
        !obj.contains_key("pid")
    }
}

#[allow(clippy::too_many_arguments)]
pub fn valid_control_request(
    request: &Value,
    expected_format: &str,
    methods: &HashSet<String>,
    owner_methods: &HashSet<String>,
    request_fields: &HashSet<String>,
    manual_detect_fields: &HashSet<String>,
    manual_detect_task_id_max: usize,
    manual_detect_param_id_max: usize,
    max_response_len: usize,
) -> bool {
    let Some(obj) = request.as_object() else {
        return false;
    };
    let keys: HashSet<String> = obj.keys().cloned().collect();
    if keys != *request_fields {
        return false;
    }
    if obj.get("format").and_then(Value::as_str) != Some(expected_format) {
        return false;
    }
    let Some(method) = obj.get("method").and_then(Value::as_str) else {
        return false;
    };
    if !methods.contains(method) {
        return false;
    }
    if !as_strict_int(obj.get("ownerId")).is_some_and(|v| v > 0) {
        return false;
    }
    let Some(task_id) = obj.get("taskId").and_then(Value::as_str) else {
        return false;
    };
    if task_id.is_empty() != owner_methods.contains(method) {
        return false;
    }
    if !obj
        .get("requestId")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty())
    {
        return false;
    }
    if as_strict_int(obj.get("deadlineUnixMs")).is_none() {
        return false;
    }
    let Some(params) = obj.get("params").and_then(Value::as_object) else {
        return false;
    };
    match method {
        "manual_detect" => {
            let pkeys: HashSet<String> = params.keys().cloned().collect();
            task_id.chars().count() <= manual_detect_task_id_max
                && pkeys == *manual_detect_fields
                && params.values().all(|v| {
                    v.as_str().is_some_and(|s| {
                        let n = s.chars().count();
                        n > 0 && n <= manual_detect_param_id_max
                    })
                })
        }
        "background" => {
            params.len() == 2
                && as_strict_int(params.get("round_num")).is_some_and(|v| v >= 1)
                && params
                    .get("tool_call_id")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty())
        }
        "swarm_agent_stop" => {
            params.len() == 1
                && params
                    .get("agent_id")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty())
        }
        "guidance_answer" => {
            params.len() == 1
                && params
                    .get("response")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.trim().is_empty() && s.chars().count() <= max_response_len)
        }
        "mcp_reconcile" => {
            params.len() == 2
                && params
                    .get("server")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.trim().is_empty())
                && matches!(
                    params.get("action").and_then(Value::as_str),
                    Some("connect" | "disconnect" | "tools")
                )
        }
        _ => params.is_empty(),
    }
}

pub fn validate_control_endpoint(endpoint: &Value, expected_format: &str) -> bool {
    let Some(obj) = endpoint.as_object() else {
        return false;
    };
    obj.get("format").and_then(Value::as_str) == Some(expected_format)
        && obj.get("host").and_then(Value::as_str) == Some("127.0.0.1")
        && as_strict_int(obj.get("port")).is_some_and(|p| p > 0 && p < 65536)
        && obj.get("serviceId").is_some_and(Value::is_string)
        && obj.get("token").is_some_and(Value::is_string)
}

// ═══════════════════════════════════════════════════════════════════════════════
//  6. persistence_store.py
// ═══════════════════════════════════════════════════════════════════════════════

pub fn turn_snapshot_is_native(messages: &[Value]) -> RpcResult<bool> {
    if messages.is_empty() {
        return Ok(false);
    }
    let mut any_native = false;
    let mut all_native = true;
    for msg in messages {
        let has_id = msg.as_object().is_some_and(|m| is_truthy(m.get("_turnId")));
        if has_id {
            any_native = true;
        } else {
            all_native = false;
        }
    }
    if any_native && !all_native {
        return Err(RpcError::value_error(
            "Hybrid turn/blob transcript cannot be compacted",
        ));
    }
    Ok(all_native)
}

#[allow(clippy::too_many_arguments)]
pub fn build_turn_compaction_payload(
    conv_id: &str,
    current_messages: &[Value],
    compacted_messages: &[Value],
    before_projections: &Map<String, Value>,
    after_projections: &Map<String, Value>,
    summary_projection_in: &Value,
    expected_revision: i64,
    command_id: &str,
    user_id: i64,
) -> RpcResult<Value> {
    if !turn_snapshot_is_native(current_messages)? {
        return Ok(Value::Null);
    }
    let mut current_by_id: HashMap<String, &Map<String, Value>> = HashMap::new();
    let mut current_order: Vec<String> = Vec::with_capacity(current_messages.len());
    for msg in current_messages {
        let Some(m) = msg.as_object() else {
            return Err(RpcError::value_error(
                "Duplicate turn identity in current transcript",
            ));
        };
        let tid = value_to_py_str(m.get("_turnId").unwrap_or(&Value::Null));
        current_order.push(tid.clone());
        current_by_id.insert(tid, m);
    }
    if current_by_id.len() != current_messages.len() {
        return Err(RpcError::value_error(
            "Duplicate turn identity in current transcript",
        ));
    }

    let mut desired_ids: Vec<String> = Vec::new();
    let mut desired_set: HashSet<String> = HashSet::new();
    let mut summary_index: Option<usize> = None;

    for (index, message) in compacted_messages.iter().enumerate() {
        let Some(m) = message.as_object() else {
            return Err(RpcError::value_error(
                "Compacted transcript messages must be objects",
            ));
        };
        let tid = val_str_or_empty(m.get("_turnId"));
        if !tid.is_empty() {
            if !current_by_id.contains_key(&tid) || desired_set.contains(&tid) {
                return Err(RpcError::value_error(
                    "Compaction changed or duplicated a turn identity",
                ));
            }
            desired_set.insert(tid.clone());
            desired_ids.push(tid);
            continue;
        }
        if summary_index.is_some()
            || m.get("_isCompactionSummary") != Some(&Value::Bool(true))
            || m.get("role").and_then(Value::as_str) != Some("assistant")
        {
            return Err(RpcError::value_error(
                "Compaction may insert exactly one synthetic assistant summary",
            ));
        }
        summary_index = Some(index);
    }
    let Some(s_idx) = summary_index else {
        return Err(RpcError::value_error(
            "Compacted transcript has no summary message",
        ));
    };

    let filtered_order: Vec<String> = current_order
        .iter()
        .filter(|tid| desired_set.contains(*tid))
        .cloned()
        .collect();
    if desired_ids != filtered_order {
        return Err(RpcError::value_error(
            "Compaction reordered retained turn identities",
        ));
    }

    let previous_turn_id = if s_idx > 0 {
        val_str_or_empty(
            compacted_messages[s_idx - 1]
                .as_object()
                .and_then(|m| m.get("_turnId")),
        )
    } else {
        String::new()
    };
    let next_turn_id = if s_idx + 1 < compacted_messages.len() {
        val_str_or_empty(
            compacted_messages[s_idx + 1]
                .as_object()
                .and_then(|m| m.get("_turnId")),
        )
    } else {
        String::new()
    };
    if previous_turn_id.is_empty() && next_turn_id.is_empty() {
        return Err(RpcError::value_error(
            "Compaction summary has no retained insertion anchor",
        ));
    }

    let mut projection_updates = Vec::new();
    for message in compacted_messages {
        let Some(m) = message.as_object() else {
            continue;
        };
        let tid = val_str_or_empty(m.get("_turnId"));
        if tid.is_empty() {
            continue;
        }
        let before = current_by_id[&tid];
        let before_proj = before_projections.get(&tid).unwrap_or(&Value::Null);
        let after_proj = after_projections.get(&tid).unwrap_or(&Value::Null);
        if before_proj == after_proj {
            continue;
        }
        let Some(rev) = as_strict_int(before.get("_projectionRevision")).filter(|&v| v >= 0) else {
            return Err(RpcError::value_error(
                "Turn projection revision is missing or invalid",
            ));
        };
        projection_updates.push(json!({
            "turn_id": tid,
            "expected_projection_revision": rev,
            "projection": after_proj,
        }));
    }

    let summary_turn_id = uuidv5_namespace_url(&format!("tofu:manual-compaction:{command_id}"));
    let mut summary_proj = summary_projection_in
        .as_object()
        .cloned()
        .unwrap_or_default();
    summary_proj.insert("_isCompactionSummary".to_string(), Value::Bool(true));

    let delete_turn_ids: Vec<String> = current_order
        .into_iter()
        .filter(|tid| !desired_set.contains(tid))
        .collect();

    Ok(json!({
        "conversation_id": conv_id,
        "user_id": user_id,
        "expected_conversation_revision": expected_revision,
        "summary_turn_id": summary_turn_id,
        "summary_projection": Value::Object(summary_proj),
        "delete_turn_ids": delete_turn_ids,
        "projection_updates": projection_updates,
        "insert_after_turn_id": previous_turn_id,
        "insert_before_turn_id": next_turn_id,
    }))
}

pub fn archive_summary_update_digest(
    summary: &str,
    receipt: Option<&Value>,
    post_messages: Option<&Value>,
) -> String {
    let receipt_json = match receipt {
        Some(v) if !v.is_null() => canonical_sorted_json(v),
        _ => String::new(),
    };
    let post_json = match post_messages {
        Some(v) if !v.is_null() => canonical_sorted_json(v),
        _ => String::new(),
    };
    let mut combined =
        String::with_capacity(summary.len() + receipt_json.len() + post_json.len() + 2);
    combined.push_str(summary);
    combined.push('\0');
    combined.push_str(&receipt_json);
    combined.push('\0');
    combined.push_str(&post_json);
    let digest = hex::encode(Sha256::digest(combined.as_bytes()));
    digest[..16].to_string()
}

// ═══════════════════════════════════════════════════════════════════════════════
//  7. external_runtime_bridge.py
// ═══════════════════════════════════════════════════════════════════════════════

const HANDOFF_MAX_PRIOR_TURNS: usize = 12;
const HANDOFF_MAX_TURN_CHARS: usize = 2000;
const HANDOFF_MAX_TOTAL_CHARS: usize = 12000;

pub fn parse_external_runtime(config: &Value) -> Value {
    let Some(raw) = config
        .as_object()
        .and_then(|c| c.get("externalRuntime"))
        .and_then(Value::as_object)
    else {
        return Value::Null;
    };
    let runtime = val_str_or_empty(raw.get("runtime")).trim().to_string();
    let subscription = val_str_or_empty(raw.get("subscription")).trim().to_string();
    if (runtime.as_str(), subscription.as_str()) != ("acp", "antigravity") {
        return Value::Null;
    }
    json!({"runtime": runtime, "subscription": subscription})
}

pub fn external_runtime_error_envelope_spec(kind: &str) -> Value {
    let (ek, sev, ret) = match kind {
        "antigravity_login_required" => ("oauth_reauth", "warning", false),
        "external_runtime_unavailable"
        | "external_runtime_protocol_error"
        | "external_runtime_turn_failed" => ("upstream_error", "warning", true),
        "external_runtime_interactive_only"
        | "external_runtime_not_connected"
        | "antigravity_cli_missing"
        | "external_runtime_model_required"
        | "external_runtime_empty_prompt" => ("task_start_failed", "warning", false),
        _ => ("task_start_failed", "error", false),
    };
    json!({"envelope_kind": ek, "severity": sev, "retryable": ret})
}

fn external_message_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Array(blocks)) => {
            let mut parts = Vec::new();
            for block in blocks {
                if let Some(m) = block.as_object() {
                    if m.get("type").and_then(Value::as_str) == Some("text") {
                        if let Some(t) = m.get("text").and_then(Value::as_str) {
                            let trimmed = t.trim();
                            if !trimmed.is_empty() {
                                parts.push(trimmed);
                            }
                        }
                    }
                }
            }
            parts.join("\n").trim().to_string()
        }
        _ => String::new(),
    }
}

pub fn extract_turn_prompt_and_handoff(messages: &[Value]) -> Value {
    let last_user_idx = messages.iter().rposition(|msg| {
        msg.as_object()
            .and_then(|m| m.get("role"))
            .and_then(Value::as_str)
            == Some("user")
    });
    let Some(last_idx) = last_user_idx else {
        return json!({
            "error": {
                "kind": "external_runtime_empty_prompt",
                "detail": "没有找到可发送给 Antigravity 的用户消息。",
                "hint": "",
            }
        });
    };
    let prompt_text = external_message_text(messages[last_idx].get("content"));
    if prompt_text.is_empty() {
        return json!({
            "error": {
                "kind": "external_runtime_empty_prompt",
                "detail": "Antigravity 当前仅支持发送非空文本消息。",
                "hint": "请输入文字说明后再发送。",
            }
        });
    }
    let prior_messages: Vec<&Map<String, Value>> = messages[..last_idx]
        .iter()
        .filter_map(Value::as_object)
        .filter(|m| {
            matches!(
                m.get("role").and_then(Value::as_str),
                Some("user" | "assistant")
            )
        })
        .collect();
    let start = prior_messages.len().saturating_sub(HANDOFF_MAX_PRIOR_TURNS);
    let mut prior_lines: Vec<String> = Vec::new();
    let mut covered_ids: Vec<String> = Vec::new();
    let mut total_chars: usize = 0;

    for (index, msg) in prior_messages[start..].iter().enumerate() {
        let mut text = external_message_text(msg.get("content"));
        if text.is_empty() {
            continue;
        }
        if text.chars().count() > HANDOFF_MAX_TURN_CHARS {
            text = format!("{}…", take_chars(&text, HANDOFF_MAX_TURN_CHARS));
        }
        let role = if msg.get("role").and_then(Value::as_str) == Some("user") {
            "User"
        } else {
            "Assistant"
        };
        let line = format!("{role}: {text}");
        let line_len = line.chars().count();
        if total_chars + line_len > HANDOFF_MAX_TOTAL_CHARS {
            break;
        }
        prior_lines.push(line);
        total_chars += line_len;
        let turn_id = {
            let mid = val_str_or_empty(msg.get("_msgId"));
            if mid.is_empty() {
                format!("msg-{index}")
            } else {
                mid
            }
        };
        covered_ids.push(turn_id);
    }
    let handoff = if prior_lines.is_empty() {
        Value::Null
    } else {
        json!({
            "objective": "Continue the existing conversation using the prior turns below.",
            "completed": prior_lines,
            "covered_turn_ids": covered_ids,
        })
    };
    json!({
        "prompt": prompt_text,
        "handoff": handoff,
    })
}

pub fn map_external_runtime_error(kind: &str, message: &str) -> Value {
    match kind {
        "runtime_auth_required" | "antigravity_login_required" | "login_required" => json!({
            "kind": "antigravity_login_required",
            "detail": "Antigravity 本机登录已失效或未完成认证。",
            "hint": "请前往「设置 → 订阅登录 → Antigravity」重新连接，或在宿主机运行 `agy acp --login` 后重试。\nReconnect Antigravity in Settings → Subscription Login, or run `agy acp --login` on the host.",
        }),
        "antigravity_cli_missing" | "missing_cli" => json!({
            "kind": "antigravity_cli_missing",
            "detail": "宿主机未检测到 Antigravity CLI (`agy`)。",
            "hint": "请前往「设置 → 订阅登录 → Antigravity」安装官方 CLI 后重试。\nInstall the official Antigravity CLI in Settings → Subscription Login and retry.",
        }),
        "runtime_unsupported" => json!({
            "kind": "external_runtime_unsupported",
            "detail": format!("Antigravity 运行时不支持当前操作：{}", if message.is_empty() { kind } else { message }),
            "hint": "",
        }),
        _ => {
            let label = if kind.is_empty() { "unavailable" } else { kind };
            let suffix = if message.is_empty() {
                String::new()
            } else {
                format!("：{message}")
            };
            json!({
                "kind": "external_runtime_unavailable",
                "detail": format!("Antigravity 运行时调用失败（{label}）{suffix}"),
                "hint": "请检查本机 `agy` 状态或稍后重试。\nCheck local `agy` CLI health in Settings → Subscription Login and retry.",
            })
        }
    }
}

pub fn check_external_runtime_interactive_only(
    config: &Map<String, Value>,
    is_child: bool,
    transient: bool,
) -> bool {
    is_child
        || transient
        || is_truthy(config.get("autopilot"))
        || is_truthy(config.get("flowDefinition"))
        || is_truthy(config.get("flowBuiltin"))
        || is_truthy(config.get("flowId"))
        || is_truthy(config.get("activeFlow"))
        || is_truthy(config.get("_coordinatorSource"))
        || is_truthy(config.get("_projectDispatchAdmission"))
        || is_truthy(config.get("_scheduledJob"))
}

// ═══════════════════════════════════════════════════════════════════════════════
//  8. child_invocation.py
// ═══════════════════════════════════════════════════════════════════════════════

const INHERITED_CHILD_CONFIG: &[&str] = &[
    "projectPath",
    "projectPaths",
    "readOnlyPaths",
    "canonicalProjectPath",
    "canonicalProjectPaths",
    "workspaceRuntimeRoots",
    "project_remote",
    "browserClientId",
    "runtimeScope",
    "systemPromptMode",
    "systemPromptBlocks",
    "_storageFreeRuntime",
    "contextExperiments",
    "contextPolicy",
    "grantedToolPermissions",
    "memoryEnabled",
    "preferencesEnabled",
    "searchMode",
    "fetchEnabled",
    "codeExecEnabled",
    "browserEnabled",
    "desktopEnabled",
    "imageGenEnabled",
    "schedulerEnabled",
    "thinkingEnabled",
    "thinkingDepth",
    "defaultThinkingDepth",
    "maxTokens",
    "temperature",
    "enabledPlugins",
    "toolApprovals",
    "toolPermissions",
    "planMode",
    "workspace",
    "workspacePolicy",
    "compaction",
    "responseFormat",
    "_toolOrchestration",
    "disableModelFallback",
    "disableAutoTurnRetry",
    "autoTurnRetryMax",
    "_pinned_provider_id",
];

pub fn inherit_child_config(
    parent_config: &Map<String, Value>,
    overrides: Option<&Map<String, Value>>,
) -> Value {
    let mut config = Map::new();
    let aliases = [
        ("thinking_enabled", "thinkingEnabled"),
        ("thinking_depth", "thinkingDepth"),
        ("max_tokens", "maxTokens"),
        ("search_mode", "searchMode"),
    ];
    let tool_keys = [
        "schemaBudgetTokens",
        "toolSearch",
        "programmaticCalling",
        "programmaticExposure",
        "resultEnvelope",
    ];
    let sources: Vec<&Map<String, Value>> = match overrides {
        Some(ov) => vec![parent_config, ov],
        None => vec![parent_config],
    };
    for source in sources {
        for (k, v) in source {
            if INHERITED_CHILD_CONFIG.contains(&k.as_str()) {
                config.insert(k.clone(), v.clone());
            }
        }
        for &(alias_k, product_k) in &aliases {
            if let Some(v) = source.get(alias_k) {
                config.insert(product_k.to_string(), v.clone());
            }
        }
        let tools_map = source.get("tools").and_then(Value::as_object);
        for &tk in &tool_keys {
            let dotted = format!("tools.{tk}");
            let chosen = tools_map
                .and_then(|tm| tm.get(tk))
                .or_else(|| source.get(&dotted));
            if let Some(val) = chosen {
                let entry = config
                    .entry("tools".to_string())
                    .or_insert_with(|| Value::Object(Map::new()));
                if let Some(m) = entry.as_object_mut() {
                    m.insert(tk.to_string(), val.clone());
                }
            }
        }
    }
    Value::Object(config)
}

#[allow(clippy::too_many_arguments)]
pub fn delegated_tool_discovery_policy(
    source: &Map<String, Value>,
    names: &HashSet<String>,
    direct_candidates: &HashSet<String>,
    parent_names: &HashSet<String>,
    initial_opt: Option<&[String]>,
    direct_names: &HashSet<String>,
) -> Value {
    let mut policy = Map::new();
    if let Some(initial) = initial_opt {
        let mut union_set: HashSet<&String> = initial.iter().collect();
        for n in names {
            if !parent_names.contains(n) {
                union_set.insert(n);
            }
        }
        let mut visible: Vec<String> = direct_candidates
            .iter()
            .filter(|n| union_set.contains(n))
            .cloned()
            .collect();
        visible.sort();
        policy.insert(
            "_toolInitialVisibleNames".to_string(),
            Value::Array(visible.into_iter().map(Value::String).collect()),
        );
    }
    for key in [
        "_toolDiscoveryPolicyByName",
        "_executableToolNamespaceByName",
        "_executableToolSearchTextByName",
    ] {
        let mut filtered = Map::new();
        if let Some(m) = source.get(key).and_then(Value::as_object) {
            for (name, val) in m {
                if names.contains(name) {
                    filtered.insert(name.clone(), val.clone());
                }
            }
        }
        policy.insert(key.to_string(), Value::Object(filtered));
    }
    for key in ["_requiredDirectToolNames", "_frontendSelectedToolNames"] {
        let mut arr = Vec::new();
        if let Some(list) = source.get(key).and_then(Value::as_array) {
            for item in list {
                if let Some(s) = item.as_str() {
                    if direct_candidates.contains(s) {
                        arr.push(Value::String(s.to_string()));
                    }
                }
            }
        }
        policy.insert(key.to_string(), Value::Array(arr));
    }
    let existing_req: HashSet<String> = policy
        .get("_requiredDirectToolNames")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let mut extra: Vec<String> = direct_names
        .iter()
        .filter(|n| direct_candidates.contains(*n) && !existing_req.contains(*n))
        .cloned()
        .collect();
    extra.sort();
    if let Some(Value::Array(req_arr)) = policy.get_mut("_requiredDirectToolNames") {
        for n in extra {
            req_arr.push(Value::String(n));
        }
    }
    Value::Object(policy)
}

#[allow(clippy::too_many_arguments)]
pub fn filter_child_checkpoint_messages(
    checkpoint_messages: &Value,
    mailbox_key: Option<&str>,
) -> RpcResult<Vec<Value>> {
    let Some(arr) = checkpoint_messages.as_array() else {
        return Err(RpcError::value_error(
            "Child checkpoint requires nonempty message objects",
        ));
    };
    if arr.is_empty() || arr.iter().any(|m| !m.is_object()) {
        return Err(RpcError::value_error(
            "Child checkpoint requires nonempty message objects",
        ));
    }
    let mut dialogue: Vec<Map<String, Value>> = Vec::new();
    for msg in arr {
        let mut m = msg.as_object().unwrap().clone();
        if matches!(
            m.get("_contextInjectionId").and_then(Value::as_str),
            Some("worker_policy" | "worker_team" | "worker_artifacts")
        ) {
            continue;
        }
        if is_truthy(m.get("_projectMessageIds")) {
            continue;
        }
        if is_truthy(m.get("_swarmMessageIds")) {
            let msg_mb = m.get("_swarmMessageMailbox").and_then(Value::as_str);
            if mailbox_key.is_none() || msg_mb != mailbox_key {
                continue;
            }
        } else {
            m.remove("_swarmMessageMailbox");
            m.remove("_swarmMessageIds");
        }
        m.remove("_projectMailbox");
        m.remove("_projectMessageIds");
        dialogue.push(m);
    }
    if let Some(first) = dialogue.first() {
        if first.get("role").and_then(Value::as_str) == Some("system")
            && !is_truthy(first.get("_contextInjectionId"))
        {
            dialogue.remove(0);
        }
    }
    Ok(dialogue.into_iter().map(Value::Object).collect())
}

pub fn build_child_objective_content(
    objective: &str,
    context: &str,
    output_contract: &str,
) -> String {
    let mut out = objective.to_string();
    if !context.is_empty() {
        out.push_str("\n\n## Context\n");
        out.push_str(context);
    }
    if !output_contract.is_empty() {
        out.push_str("\n\n## Result contract\n");
        out.push_str(output_contract);
    }
    out
}

pub fn build_child_worker_policy_text(role_policy: &str, team_guidance: &str) -> String {
    let team = if team_guidance.is_empty() {
        String::new()
    } else {
        format!("\n{team_guidance}")
    };
    format!(
        "{role_policy}{team}\n\nWork only on the delegated objective. The supplied \
         tool catalog is your authority; never emulate missing privileged tools. \
         You share a workspace: preserve changes made by the user and other agents. \
         You cannot ask the human or delegate further; report missing capabilities \
         in your result. Return findings, evidence, artifact paths and remaining work."
    )
}

// ═══════════════════════════════════════════════════════════════════════════════
//  9. executor_image/_resolve.py & _register.py
// ═══════════════════════════════════════════════════════════════════════════════

pub fn extract_image_gen_history(messages: &[Value], tool_rounds: &[Value]) -> Vec<Value> {
    let mut history = Vec::new();
    for msg in messages {
        let Some(m) = msg.as_object() else {
            continue;
        };
        if m.get("role").and_then(Value::as_str) != Some("tool") {
            continue;
        }
        let Some(content) = m.get("content").and_then(Value::as_array) else {
            continue;
        };
        let mut image_b64 = String::new();
        let mut mime_type = "image/png".to_string();
        let mut text_desc = String::new();
        let mut has_image = false;
        for block in content {
            let Some(b) = block.as_object() else {
                continue;
            };
            match b.get("type").and_then(Value::as_str) {
                Some("image_url") => {
                    let url = b
                        .get("image_url")
                        .and_then(Value::as_object)
                        .and_then(|im| im.get("url"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if url.starts_with("data:") {
                        if let Some((header, b64_part)) = url.split_once(',') {
                            if let Some((_, after_colon)) = header.split_once(':') {
                                mime_type = after_colon
                                    .split(';')
                                    .next()
                                    .unwrap_or("image/png")
                                    .to_string();
                                image_b64 = b64_part.to_string();
                                has_image = true;
                            }
                        }
                    }
                }
                Some("text") => {
                    text_desc = b
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                }
                _ => {}
            }
        }
        if has_image && !image_b64.is_empty() && text_desc.contains("Image generated") {
            let prompt = text_desc
                .split('\n')
                .find_map(|line| line.strip_prefix("Prompt: "))
                .unwrap_or("")
                .to_string();
            history.push(json!({
                "prompt": prompt,
                "image_b64": image_b64,
                "text": "",
                "mime_type": mime_type,
            }));
        }
    }

    for sr in tool_rounds {
        let Some(s) = sr.as_object() else {
            continue;
        };
        if s.get("toolName").and_then(Value::as_str) != Some("generate_image") {
            continue;
        }
        let Some(results) = s.get("results").filter(|v| is_truthy(Some(v))) else {
            continue;
        };
        let meta = match results {
            Value::Array(arr) => arr.first().and_then(Value::as_object),
            Value::Object(m) => Some(m),
            _ => None,
        };
        let Some(meta) = meta else {
            continue;
        };
        let data_uri = meta
            .get("imageDataUri")
            .and_then(Value::as_str)
            .unwrap_or("");
        if data_uri.is_empty() {
            continue;
        }
        let (mime_type, image_b64) = if data_uri.starts_with("data:") {
            let Some((header, b64_part)) = data_uri.split_once(',') else {
                continue;
            };
            let Some((_, after_colon)) = header.split_once(':') else {
                continue;
            };
            (
                after_colon
                    .split(';')
                    .next()
                    .unwrap_or("image/png")
                    .to_string(),
                b64_part.to_string(),
            )
        } else {
            ("image/png".to_string(), data_uri.to_string())
        };
        if image_b64.is_empty() {
            continue;
        }
        history.push(json!({
            "prompt": meta.get("imagePrompt").and_then(Value::as_str).unwrap_or(""),
            "image_b64": image_b64,
            "text": meta.get("imageText").and_then(Value::as_str).unwrap_or(""),
            "mime_type": mime_type,
        }));
    }
    history
}

#[allow(clippy::too_many_arguments)]
pub fn build_generate_image_success_payload(
    prompt: &str,
    aspect_ratio: &str,
    resolution: &str,
    model_used: &str,
    image_mode: &str,
    source_display_url: &str,
    data_uri: &str,
    text_response: &str,
    saved_url: &str,
    project_save_path: &str,
    output_path: &str,
    project_enabled: bool,
    svg_saved_url: &str,
    svg_project_path: &str,
    svg_failed: bool,
    retries_429: i64,
    thumb_data_uri: &str,
    thumb_mime: &str,
    orig_bytes: i64,
    thumb_bytes: i64,
    compression_applied: bool,
) -> Value {
    let mut badge_suffix = if retries_429 != 0 {
        format!(" (429×{retries_429})")
    } else {
        String::new()
    };
    if svg_failed {
        badge_suffix.push_str(" ⚠ svg failed");
    }
    let mut meta = Map::new();
    meta.insert(
        "toolName".to_string(),
        Value::String("generate_image".to_string()),
    );
    meta.insert(
        "imageDataUri".to_string(),
        Value::String(data_uri.to_string()),
    );
    meta.insert("imagePrompt".to_string(), Value::String(prompt.to_string()));
    meta.insert(
        "imageAspectRatio".to_string(),
        Value::String(aspect_ratio.to_string()),
    );
    meta.insert(
        "imageResolution".to_string(),
        Value::String(resolution.to_string()),
    );
    meta.insert(
        "imageModel".to_string(),
        Value::String(model_used.to_string()),
    );
    meta.insert(
        "imageText".to_string(),
        Value::String(text_response.to_string()),
    );
    meta.insert(
        "imageMode".to_string(),
        Value::String(image_mode.to_string()),
    );
    meta.insert(
        "badge".to_string(),
        Value::String(format!("✓ {model_used}{badge_suffix}")),
    );
    if !source_display_url.is_empty() {
        meta.insert(
            "imageSourceUrl".to_string(),
            Value::String(source_display_url.to_string()),
        );
    }
    if !saved_url.is_empty() {
        meta.insert(
            "imageSavedUrl".to_string(),
            Value::String(saved_url.to_string()),
        );
    }
    if !project_save_path.is_empty() {
        meta.insert(
            "imageProjectPath".to_string(),
            Value::String(project_save_path.to_string()),
        );
    }
    if !svg_saved_url.is_empty() {
        meta.insert(
            "svgSavedUrl".to_string(),
            Value::String(svg_saved_url.to_string()),
        );
    }
    if !svg_project_path.is_empty() {
        meta.insert(
            "svgProjectPath".to_string(),
            Value::String(svg_project_path.to_string()),
        );
    }

    let mut fallback_parts = vec![format!("Image generated successfully using {model_used}.")];
    if !text_response.is_empty() {
        fallback_parts.push(format!("Model response: {text_response}"));
    }
    fallback_parts.push(format!("Prompt: {}", take_chars(prompt, 200)));
    fallback_parts.push(format!(
        "Aspect ratio: {aspect_ratio}, Resolution: {resolution}"
    ));
    let edit_ref = if !project_save_path.is_empty() {
        project_save_path
    } else {
        saved_url
    };
    if !edit_ref.is_empty() {
        fallback_parts.push(format!(
            "To EDIT this image later (recolor, change background, add/remove \
             objects, restyle, etc.), call generate_image again with \
             source_image=\"{edit_ref}\" and describe the change in the prompt."
        ));
    }
    if !project_save_path.is_empty() {
        fallback_parts.push(format!("Image saved to project path: {project_save_path}"));
    } else if !output_path.is_empty() {
        if !project_enabled {
            fallback_parts.push(format!(
                "Note: output_path=\"{output_path}\" was specified but no project is active. \
                 Image was saved to the server uploads folder only."
            ));
        } else {
            fallback_parts.push(format!(
                "Note: Failed to save image to project path \"{output_path}\". \
                 Image was saved to the server uploads folder instead."
            ));
        }
    }
    if !svg_project_path.is_empty() {
        fallback_parts.push(format!(
            "SVG version saved to project path: {svg_project_path}"
        ));
    } else if !svg_saved_url.is_empty() {
        fallback_parts.push(format!("SVG version saved to: {svg_saved_url}"));
    } else if svg_failed {
        fallback_parts.push(
            "Note: SVG conversion was requested (svg=true) but failed — only the \
             PNG was saved. See server logs ([Tool:generate_image] SVG …) for details."
                .to_string(),
        );
    }
    let fmt = thumb_mime.rsplit('/').next().unwrap_or(thumb_mime);
    let tool_content = json!({
        "__screenshot__": true,
        "dataUrl": thumb_data_uri,
        "format": fmt,
        "originalSize": orig_bytes,
        "compressedSize": thumb_bytes,
        "compressionApplied": compression_applied,
        "_text_fallback": fallback_parts.join("\n"),
    });
    json!({
        "meta": Value::Object(meta),
        "tool_content": tool_content,
    })
}

// ═══════════════════════════════════════════════════════════════════════════════
//  10. wait_interruption.py & 11. entry.py & 13. spawn.py
// ═══════════════════════════════════════════════════════════════════════════════

pub fn format_waiting_inputs(
    pending_items: &[Value],
    committed: &[Value],
    arrived: &[Value],
    preview_chars: usize,
) -> Vec<Value> {
    let mut blocks: HashSet<String> = HashSet::new();
    let mut combined: Vec<&Value> = Vec::with_capacity(pending_items.len() + committed.len());
    for item in pending_items {
        if let Some(bid) = item.get("blockId").and_then(Value::as_str) {
            blocks.insert(bid.to_string());
        }
        combined.push(item);
    }
    for item in committed {
        let bid = item.get("blockId").and_then(Value::as_str).unwrap_or("");
        if !blocks.contains(bid) {
            combined.push(item);
        }
    }
    let mut waiting = Vec::new();
    for item in combined {
        let Some(m) = item.as_object() else {
            continue;
        };
        let preview = take_chars(&val_str_or_empty(m.get("value")), preview_chars);
        if m.get("mode").and_then(Value::as_str) == Some("background-command") {
            let source = {
                let c = val_str_or_empty(m.get("command"));
                if c.is_empty() {
                    "run_command".to_string()
                } else {
                    c
                }
            };
            waiting.push(json!({
                "kind": "background_command",
                "source": source,
                "id": m.get("commandId").cloned().unwrap_or(Value::Null),
                "preview": preview,
            }));
            continue;
        }
        if let Some(author) = m.get("steerAuthor").and_then(Value::as_object) {
            let origin = author.get("origin").and_then(Value::as_object);
            let channel = origin
                .and_then(|o| o.get("channel"))
                .and_then(Value::as_object);
            let source = if origin.is_some_and(|o| is_truthy(o.get("forwardedFrom"))) {
                "Global Router forward".to_string()
            } else if let Some(ch) = channel {
                let ch_name = {
                    let c = val_str_or_empty(ch.get("channel"));
                    if c.is_empty() {
                        "external".to_string()
                    } else {
                        c
                    }
                };
                format!("{ch_name} channel")
            } else {
                "typed in this conversation".to_string()
            };
            waiting.push(json!({
                "kind": "human",
                "source": source,
                "preview": preview,
            }));
            continue;
        }
        let message = m.get("_user_msg").and_then(Value::as_object);
        let origin = message
            .and_then(|um| um.get("origin"))
            .and_then(Value::as_object);
        let initiator = {
            let a = origin
                .map(|o| val_str_or_empty(o.get("initiator")))
                .unwrap_or_default();
            if !a.is_empty() {
                a
            } else {
                let b = message
                    .map(|um| val_str_or_empty(um.get("_initiator")))
                    .unwrap_or_default();
                if !b.is_empty() {
                    b
                } else {
                    "unattributed".to_string()
                }
            }
        };
        let sender = origin
            .map(|o| val_str_or_empty(o.get("sourceConversationId")))
            .unwrap_or_default();
        let source = if !sender.is_empty() {
            format!("{initiator} {sender}")
        } else {
            initiator
        };
        waiting.push(json!({
            "kind": "nonhuman",
            "source": source,
            "preview": preview,
        }));
    }
    for msg in arrived {
        if let Some(m) = msg.as_object() {
            let content = m.get("content").and_then(Value::as_str).unwrap_or("");
            waiting.push(json!({
                "kind": "project_message",
                "source": m.get("sender").cloned().unwrap_or(Value::Null),
                "id": m.get("id").cloned().unwrap_or(Value::Null),
                "preview": take_chars(content, preview_chars),
            }));
        }
    }
    waiting
}

#[allow(clippy::too_many_arguments)]
pub fn build_chat_config(
    model: &str,
    config: &Value,
    max_tokens: &Value,
    temperature: &Value,
    tools: &Value,
    response_format: &Value,
    thinking_depth: &Value,
    user: &str,
) -> Value {
    let mut cfg = config.as_object().cloned().unwrap_or_default();
    if !model.is_empty() {
        cfg.insert("model".to_string(), Value::String(model.to_string()));
    }
    if !cfg.contains_key("thinkingDepth") {
        let td = val_str_or_empty(Some(thinking_depth));
        cfg.insert("thinkingDepth".to_string(), Value::String(td));
    }
    if !max_tokens.is_null() && !cfg.contains_key("maxTokens") {
        cfg.insert("maxTokens".to_string(), max_tokens.clone());
    }
    if !temperature.is_null() && !cfg.contains_key("temperature") {
        cfg.insert("temperature".to_string(), temperature.clone());
    }
    if !tools.is_null() && !cfg.contains_key("tools") {
        cfg.insert("tools".to_string(), tools.clone());
    }
    if !response_format.is_null() && !cfg.contains_key("responseFormat") {
        cfg.insert("responseFormat".to_string(), response_format.clone());
    }
    if !user.is_empty() && !cfg.contains_key("user") {
        cfg.insert("user".to_string(), Value::String(user.to_string()));
    }
    Value::Object(cfg)
}

pub fn evaluate_queue_phase(snapshot: &Value, previous_signature: &Value) -> Value {
    let Some(obj) = snapshot.as_object() else {
        return json!({"state": "not_queued"});
    };
    if obj.get("taskState").and_then(Value::as_str) != Some("queued") {
        return json!({"state": "not_queued"});
    }
    let parse_int_or = |key: &str, fallback: i64| -> Option<i64> {
        match obj.get(key) {
            None | Some(Value::Null) => Some(fallback),
            Some(v) if !is_truthy(Some(v)) => Some(fallback),
            Some(v) => as_int_like(Some(v)),
        }
    };
    let (Some(pos_raw), Some(queued_raw), Some(act_raw), Some(cap_raw)) = (
        parse_int_or("queuePosition", 1),
        parse_int_or("queued", 1),
        parse_int_or("active", 0),
        parse_int_or("capacity", 1),
    ) else {
        return json!({"state": "unparseable"});
    };
    let wait_raw = match obj.get("queuedForSeconds") {
        None | Some(Value::Null) => Some(0.0),
        Some(v) if !is_truthy(Some(v)) => Some(0.0),
        Some(v) => as_finite_f64(Some(v)),
    };
    let Some(wait_f) = wait_raw else {
        return json!({"state": "unparseable"});
    };
    let position = pos_raw.max(1);
    let queued = queued_raw.max(1);
    let active = act_raw.max(0);
    let capacity = cap_raw.max(1);
    let wait_seconds = (wait_f.trunc() as i64).max(0);
    let bucket = if wait_seconds < 60 {
        wait_seconds / 20
    } else {
        2 + (wait_seconds / 60)
    };
    let signature = json!([position, active, capacity, bucket]);
    let changed = previous_signature != &signature;
    json!({
        "state": "queued",
        "signature": signature,
        "changed": changed,
        "detail": format!(
            "Waiting in the server AI-task queue at position {position}; \
             {active}/{capacity} slots are active; waited {wait_seconds}s \
             (not model/API quota)."
        ),
        "detailArgs": {
            "position": position,
            "queued": queued,
            "active": active,
            "capacity": capacity,
            "waitSeconds": wait_seconds,
        },
        "position": position,
        "queued": queued,
        "active": active,
        "capacity": capacity,
        "waitSeconds": wait_seconds,
    })
}

// ═══════════════════════════════════════════════════════════════════════════════
//  12. native_* pure helpers
//      (native_model_account, native_file_evidence, native_terminal,
//       native_http_policy, native_resources, native_progress, mcp_result_media)
// ═══════════════════════════════════════════════════════════════════════════════

fn bounded_text(val: Option<&Value>, limit: usize, allow_empty: bool) -> Option<String> {
    let s = val.and_then(Value::as_str)?;
    if s.chars().count() > limit || (s.is_empty() && !allow_empty) {
        return None;
    }
    Some(s.to_string())
}

#[allow(clippy::too_many_arguments)]
pub fn build_cache_exchange_record(
    task_meta: &Map<String, Value>,
    task_id: &Value,
    round_ordinal: &Value,
    usage_meta: &Map<String, Value>,
    receipt: &Map<String, Value>,
    exchange: &Map<String, Value>,
    frame_kinds: &HashSet<String>,
    full_reasons: &HashSet<String>,
    frame_encodings: &HashSet<String>,
) -> Value {
    let max_safe_int: i64 = 1i64 << 53;
    let frame_sha = receipt
        .get("frame_sha256")
        .and_then(Value::as_str)
        .filter(|s| re_sha256_hex().is_match(s))
        .map(|s| Value::String(s.to_string()))
        .unwrap_or(Value::Null);
    let frame_bytes = as_strict_int(receipt.get("frame_bytes"))
        .filter(|&v| (0..max_safe_int).contains(&v))
        .map(Value::from)
        .unwrap_or(Value::Null);
    let frame_kind = receipt
        .get("frame_kind")
        .and_then(Value::as_str)
        .filter(|s| frame_kinds.contains(*s))
        .map(|s| Value::String(s.to_string()))
        .unwrap_or(Value::Null);
    let frame_reason = receipt
        .get("frame_reason")
        .and_then(Value::as_str)
        .filter(|s| full_reasons.contains(*s))
        .map(|s| Value::String(s.to_string()))
        .unwrap_or(Value::Null);
    let frame_enc = receipt
        .get("frame_content_encoding")
        .and_then(Value::as_str)
        .filter(|s| frame_encodings.contains(*s))
        .map(|s| Value::String(s.to_string()))
        .unwrap_or(Value::Null);

    let mut ex_out = exchange.clone();
    for (k, v) in [
        ("frame_sha256", frame_sha),
        ("frame_bytes", frame_bytes),
        ("frame_kind", frame_kind),
        ("frame_reason", frame_reason),
        ("frame_content_encoding", frame_enc),
    ] {
        ex_out.entry(k.to_string()).or_insert(v);
    }

    let task_val = if task_id.is_string() {
        bounded_text(Some(task_id), 160, false)
    } else {
        bounded_text(task_meta.get("id"), 160, false)
    };
    let conv_val = bounded_text(task_meta.get("convId"), 128, false)
        .or_else(|| bounded_text(task_meta.get("conversationId"), 128, false));
    let round_val = as_strict_int(Some(round_ordinal))
        .filter(|&v| (0..max_safe_int).contains(&v))
        .map(Value::from)
        .unwrap_or(Value::Null);
    let model_val = bounded_text(usage_meta.get("model"), 160, false)
        .or_else(|| bounded_text(usage_meta.get("dispatch_model"), 160, false))
        .or_else(|| bounded_text(task_meta.get("model"), 160, false))
        .or_else(|| bounded_text(task_meta.get("config_model"), 160, false));
    let provider_val = bounded_text(usage_meta.get("provider_id"), 128, false)
        .or_else(|| bounded_text(usage_meta.get("dispatch_provider_id"), 128, false))
        .or_else(|| bounded_text(task_meta.get("provider_id"), 128, false));

    json!({
        "task": task_val.map(Value::String).unwrap_or(Value::Null),
        "conversation": conv_val.map(Value::String).unwrap_or(Value::Null),
        "round": round_val,
        "model": model_val.map(Value::String).unwrap_or(Value::Null),
        "provider": provider_val.map(Value::String).unwrap_or(Value::Null),
        "exchange": Value::Object(ex_out),
    })
}

pub fn validate_pending_tool_calls(
    state: &Value,
    require_write_file: bool,
) -> RpcResult<Vec<Value>> {
    let calls_opt = state
        .as_object()
        .and_then(|s| s.get("messages"))
        .and_then(Value::as_array)
        .and_then(|m| m.last())
        .and_then(Value::as_object)
        .and_then(|last| last.get("tool_calls"))
        .and_then(Value::as_array);
    let Some(calls) = calls_opt else {
        return Err(RpcError::value_error(
            "native tool recovery requires a complete uniquely identified batch",
        ));
    };
    if calls.is_empty() {
        return Err(RpcError::value_error(
            "native tool recovery requires a complete uniquely identified batch",
        ));
    }
    let mut ids: HashSet<&str> = HashSet::with_capacity(calls.len());
    for call in calls {
        let Some(cobj) = call.as_object() else {
            return Err(RpcError::value_error(
                "native tool recovery requires a complete uniquely identified batch",
            ));
        };
        let Some(cid) = cobj
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            return Err(RpcError::value_error(
                "native tool recovery requires a complete uniquely identified batch",
            ));
        };
        let Some(fname) = cobj
            .get("function")
            .and_then(Value::as_object)
            .and_then(|f| f.get("name"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            return Err(RpcError::value_error(
                "native tool recovery requires a complete uniquely identified batch",
            ));
        };
        if !ids.insert(cid) {
            return Err(RpcError::value_error(
                "native tool recovery requires a complete uniquely identified batch",
            ));
        }
        let _ = fname;
    }
    if require_write_file
        && calls.iter().any(|c| {
            c.get("function")
                .and_then(|f| f.get("name"))
                .and_then(Value::as_str)
                != Some("write_file")
        })
    {
        return Err(RpcError::value_error(
            "native file recovery supports complete write_file batches only",
        ));
    }
    Ok(calls.clone())
}

pub fn build_file_recovery_occurrences(
    state: &Value,
    references: &[Value],
) -> RpcResult<Vec<Value>> {
    let calls = state
        .get("tool_recovery")
        .and_then(|tr| tr.get("calls"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let next_round = state.get("next_round");
    let mut out = Vec::with_capacity(calls.len().min(references.len()));
    for (item, reference) in calls.iter().zip(references.iter()) {
        let num_val = item.get("tool_round").or(next_round);
        let Some(number) = as_strict_u64(num_val).filter(|&v| v >= 1) else {
            return Err(RpcError::value_error(
                "native file recovery tool round is invalid",
            ));
        };
        out.push(json!([
            item.get("call_id").cloned().unwrap_or(Value::Null),
            reference.get("operationId").cloned().unwrap_or(Value::Null),
            number,
        ]));
    }
    Ok(out)
}

pub fn task_lifetime_matches(task_meta: &Map<String, Value>, transient: &Value) -> bool {
    let Some(is_transient) = transient.as_bool() else {
        return false;
    };
    if is_transient {
        if task_meta.get("config_is_dict") != Some(&Value::Bool(true)) {
            return false;
        }
        return task_meta.get("_transientRuntime") == Some(&Value::Bool(true))
            && !is_truthy(task_meta.get("_attemptId"))
            && !is_truthy(task_meta.get("_turnId"))
            && !is_truthy(task_meta.get("_billingUserId"))
            && !is_truthy(task_meta.get("_nativeBillingSettlement"))
            && !is_truthy(task_meta.get("_resumeSource"));
    }
    !is_truthy(task_meta.get("_transientRuntime"))
}

pub fn compile_native_http_policy(
    defaults: &Map<String, Value>,
    overrides: &Value,
) -> RpcResult<Value> {
    const FIELDS: &[&str] = &[
        "connections",
        "idle_connections",
        "keepalive_ms",
        "connect_ms",
        "request_headers_ms",
        "write_ms",
        "pool_wait_ms",
        "stream_idle_ms",
        "drain_timeout_ms",
        "drain_bytes",
        "drain_chunks",
    ];
    const NULLABLE: &[&str] = &["request_headers_ms", "write_ms", "stream_idle_ms"];

    let ov_map = if overrides.is_null() {
        Map::new()
    } else if let Some(m) = overrides.as_object() {
        m.clone()
    } else {
        return Err(RpcError::value_error(
            "native HTTP policy overrides require known transport fields",
        ));
    };
    if ov_map.keys().any(|k| !FIELDS.contains(&k.as_str())) {
        return Err(RpcError::value_error(
            "native HTTP policy overrides require known transport fields",
        ));
    }

    let millis = |val: Option<&Value>| -> RpcResult<u64> {
        let Some(Value::Number(n)) = val else {
            return Err(RpcError::value_error(
                "native HTTP duration requires finite positive transport policy",
            ));
        };
        let Some(sec) = n.as_f64() else {
            return Err(RpcError::value_error(
                "native HTTP duration requires finite positive transport policy",
            ));
        };
        let max_sec = (u64::MAX as f64) / 1000.0;
        if !sec.is_finite() || sec <= 0.0 || sec > max_sec {
            return Err(RpcError::value_error(
                "native HTTP duration requires finite positive transport policy",
            ));
        }
        Ok((sec * 1000.0).ceil() as u64)
    };

    let idle_sec = defaults
        .get("stream_idle_s")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let max_keepalive = as_strict_int(defaults.get("max_keepalive_connections")).unwrap_or(0);
    let mut policy = Map::new();
    policy.insert("connections".to_string(), Value::from(max_keepalive.max(1)));
    policy.insert("idle_connections".to_string(), Value::from(max_keepalive));
    policy.insert(
        "keepalive_ms".to_string(),
        Value::from(millis(defaults.get("keepalive_expiry_s"))?),
    );
    policy.insert(
        "connect_ms".to_string(),
        Value::from(millis(defaults.get("connect_timeout"))?),
    );
    policy.insert("request_headers_ms".to_string(), Value::Null);
    policy.insert(
        "write_ms".to_string(),
        Value::from(millis(defaults.get("write_timeout"))?),
    );
    policy.insert(
        "pool_wait_ms".to_string(),
        Value::from(millis(defaults.get("connect_timeout"))?),
    );
    policy.insert(
        "stream_idle_ms".to_string(),
        if idle_sec > 0.0 {
            Value::from(millis(defaults.get("stream_idle_s"))?)
        } else {
            Value::Null
        },
    );
    policy.insert(
        "drain_timeout_ms".to_string(),
        Value::from(millis(defaults.get("drain_timeout_s"))?),
    );
    policy.insert(
        "drain_bytes".to_string(),
        defaults.get("drain_bytes").cloned().unwrap_or(Value::Null),
    );
    policy.insert(
        "drain_chunks".to_string(),
        defaults.get("drain_chunks").cloned().unwrap_or(Value::Null),
    );

    for (k, v) in ov_map {
        policy.insert(k, v);
    }

    for (key, value) in &policy {
        if value.is_null() && NULLABLE.contains(&key.as_str()) {
            continue;
        }
        let min_val: u64 = if key == "idle_connections" { 0 } else { 1 };
        let ok = as_strict_u64(Some(value)).is_some_and(|v| v >= min_val);
        if !ok {
            return Err(RpcError::value_error(
                "native HTTP policy requires valid byte/count/millisecond bounds",
            ));
        }
    }
    Ok(Value::Object(policy))
}

pub fn compile_native_resources(
    configuration: &Value,
    capacity_val: &Value,
    configuration_bytes: i64,
    frame_bytes_in: i64,
) -> RpcResult<Value> {
    let Some(cfg_obj) = configuration.as_object() else {
        return Err(RpcError::value_error(
            "native resources require issued launch and transport bounds",
        ));
    };
    let Some(capacity) = as_strict_int(Some(capacity_val)).filter(|&v| v > 0) else {
        return Err(RpcError::value_error(
            "native resources require issued launch and transport bounds",
        ));
    };
    let context_bytes = capacity.min(configuration_bytes).min(frame_bytes_in);
    let frame_bytes = capacity.min(frame_bytes_in);
    let defaults = [
        ("event_bytes", frame_bytes),
        ("output_bytes", frame_bytes),
        ("request_bytes", context_bytes),
        ("retained_bytes", context_bytes),
        ("feedback_bytes", context_bytes),
        ("tool_frame_bytes", frame_bytes),
        ("tool_calls", frame_bytes),
        ("round_preparation_bytes", context_bytes),
    ];
    let mut result = cfg_obj.clone();
    for (key, default_val) in defaults {
        let entry = result
            .entry(key.to_string())
            .or_insert_with(|| Value::from(default_val));
        if as_strict_int(Some(entry)).is_none_or(|v| v <= 0) {
            return Err(RpcError::value_error(
                "native resources require positive byte/count bounds",
            ));
        }
    }
    for key in ["rounds", "deadline_ms", "total_tool_calls"] {
        let entry = result.entry(key.to_string()).or_insert(Value::Null);
        if !entry.is_null() {
            let min_v = if key == "total_tool_calls" { 0 } else { 1 };
            if as_strict_int(Some(entry)).is_none_or(|v| v < min_v) {
                return Err(RpcError::value_error(
                    "native resources require valid optional execution limits",
                ));
            }
        }
    }
    Ok(Value::Object(result))
}

pub fn update_native_progress_batch(
    batch_in: &Value,
    round_num: i64,
    digest: Option<&str>,
    signature: Option<&str>,
    feedback_bytes: usize,
) -> Value {
    let same_round = batch_in
        .as_object()
        .is_some_and(|b| as_strict_int(b.get("round")) == Some(round_num));
    let (calls, mut evidence_map, mut failures_set, mut all_failed, mut complete): (
        i64,
        Vec<(String, i64)>,
        BTreeSet<String>,
        bool,
        bool,
    ) = if same_round {
        let b = batch_in.as_object().unwrap();
        let calls = as_int_like(b.get("calls")).unwrap_or(0);
        let ev: Vec<(String, i64)> = b
            .get("evidence")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|pair| {
                        let arr = pair.as_array()?;
                        Some((arr.first()?.as_str()?.to_string(), as_int_like(arr.get(1))?))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let fails: BTreeSet<String> = b
            .get("failures")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let af = b.get("all_failed").and_then(Value::as_bool).unwrap_or(true);
        let comp = b.get("complete").and_then(Value::as_bool).unwrap_or(true);
        (calls, ev, fails, af, comp)
    } else {
        (0, Vec::new(), BTreeSet::new(), true, true)
    };

    all_failed = all_failed && signature.is_some();
    let mut size: usize = 0;
    if complete {
        if let Some(d) = digest {
            if let Some((_, c)) = evidence_map.iter_mut().find(|(k, _)| k == d) {
                *c += 1;
            } else {
                evidence_map.push((d.to_string(), 1));
            }
        }
        if all_failed {
            if let Some(sig) = signature {
                failures_set.insert(sig.to_string());
            }
        } else {
            failures_set.clear();
        }
        size = evidence_map
            .iter()
            .map(|(d, c)| d.chars().count() + c.to_string().len() + 1)
            .sum::<usize>()
            + failures_set.iter().map(|s| s.len()).sum::<usize>();
        if size > feedback_bytes {
            evidence_map.clear();
            failures_set.clear();
            size = 0;
            complete = false;
        }
    }
    json!({
        "round": round_num,
        "calls": calls + 1,
        "evidence": evidence_map.into_iter().map(|(d, c)| json!([d, c])).collect::<Vec<_>>(),
        "failures": failures_set.into_iter().map(Value::String).collect::<Vec<_>>(),
        "all_failed": all_failed,
        "complete": complete,
        "bytes": size,
    })
}

pub fn degraded_persistent_event(event: &Map<String, Value>, reason: &str) -> Value {
    const FIELDS: &[&str] = &[
        "type",
        "kind",
        "model",
        "roundNum",
        "turn",
        "inspectorRef",
        "label",
        "messageCount",
        "agentId",
        "agentRole",
        "taskId",
        "attemptId",
        "requestId",
        "conversationId",
        "turnId",
        "executionAtMs",
        "executionOriginAtMs",
        "executionClockId",
    ];
    let mut degraded = Map::new();
    for &key in FIELDS {
        if let Some(v) = event.get(key) {
            degraded.insert(key.to_string(), v.clone());
        }
    }
    if !degraded.contains_key("messageCount") {
        if let Some(msgs) = event.get("messages").and_then(Value::as_array) {
            degraded.insert("messageCount".to_string(), Value::from(msgs.len() as i64));
        }
    }
    degraded.insert("degraded".to_string(), Value::Bool(true));
    degraded.insert(
        "degradedReason".to_string(),
        Value::String(reason.to_string()),
    );
    Value::Object(degraded)
}

#[allow(clippy::too_many_arguments)]
pub fn evaluate_mcp_image_precheck(
    index: usize,
    total_payloads: usize,
    payload: &Value,
    source_tool: &str,
    tool_call_id: &str,
    has_owner: bool,
    existing_images_count: usize,
    max_images_per_turn: usize,
    max_image_bytes: usize,
) -> Value {
    if index >= max_images_per_turn {
        return json!({
            "stop": true,
            "receipt": {
                "type": "image",
                "status": "unavailable",
                "sourceOrdinal": index,
                "view": "source",
                "mimeType": "",
                "reason": "image_count_limit",
                "omittedCount": total_payloads.saturating_sub(index),
            }
        });
    }
    let obj = payload.as_object();
    let ordinal = obj
        .and_then(|m| as_strict_int(m.get("sourceOrdinal")))
        .filter(|&v| v >= 0)
        .unwrap_or(index as i64);
    let mime = obj
        .and_then(|m| m.get("mimeType"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut receipt = Map::new();
    receipt.insert("type".to_string(), Value::String("image".to_string()));
    receipt.insert(
        "status".to_string(),
        Value::String("unavailable".to_string()),
    );
    receipt.insert(
        "sourceTool".to_string(),
        Value::String(source_tool.to_string()),
    );
    receipt.insert(
        "toolCallId".to_string(),
        Value::String(tool_call_id.to_string()),
    );
    receipt.insert("sourceOrdinal".to_string(), Value::from(ordinal));
    receipt.insert("view".to_string(), Value::String("source".to_string()));
    receipt.insert("mimeType".to_string(), Value::String(mime.to_string()));
    if let Some(cap) = obj.and_then(|m| m.get("caption")).and_then(Value::as_str) {
        receipt.insert("caption".to_string(), Value::String(take_chars(cap, 2048)));
    }
    let mut reason: Option<Value> =
        if obj.and_then(|m| m.get("status")).and_then(Value::as_str) == Some("unavailable") {
            obj.and_then(|m| m.get("reason"))
                .filter(|v| is_truthy(Some(v)))
                .cloned()
        } else {
            None
        };
    if !has_owner && reason.is_none() {
        reason = Some(Value::String("owner_unavailable".to_string()));
    }
    if existing_images_count >= max_images_per_turn && reason.is_none() {
        reason = Some(Value::String("image_count_limit".to_string()));
    }
    let encoded = obj.and_then(|m| m.get("data")).and_then(Value::as_str);
    let max_b64_len = 4 * max_image_bytes.div_ceil(3);
    match encoded {
        None | Some("") => {
            if reason.is_none() {
                reason = Some(Value::String("invalid_base64".to_string()));
            }
        }
        Some(s) if s.chars().count() > max_b64_len && reason.is_none() => {
            reason = Some(Value::String("image_byte_limit".to_string()));
        }
        _ => {}
    }
    if let Some(r) = reason {
        receipt.insert("reason".to_string(), r);
        return json!({
            "stop": false,
            "reject": true,
            "ordinal": ordinal,
            "receipt": Value::Object(receipt),
        });
    }
    let declared_raw = mime.trim().to_ascii_lowercase();
    let declared = if declared_raw == "image/jpg" {
        "image/jpeg".to_string()
    } else {
        declared_raw
    };
    json!({
        "stop": false,
        "reject": false,
        "ordinal": ordinal,
        "declared_mime": declared,
        "receipt": Value::Object(receipt),
    })
}

// ═══════════════════════════════════════════════════════════════════════════════
//  RPC Dispatcher
// ═══════════════════════════════════════════════════════════════════════════════

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    let empty_map = Map::new();
    match op {
        "runtime_and_workspace.truncate_persist_description" => {
            Ok(Value::String(truncate_persist_description(
                payload
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
            )))
        }
        "runtime_and_workspace.describe_persist_filename" => {
            match describe_persist_filename(
                payload.get("name").and_then(Value::as_str).unwrap_or(""),
            ) {
                Some((tool, desc)) => Ok(json!([tool, desc])),
                None => Ok(Value::Null),
            }
        }
        "runtime_and_workspace.persist_friendly_label" => {
            Ok(Value::String(persist_friendly_label(
                payload
                    .get("tool_name")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                payload
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
            )))
        }
        "runtime_and_workspace.work_result_summary" => Ok(Value::String(work_result_summary(
            payload.get("receipt").unwrap_or(&Value::Null),
        ))),
        "runtime_and_workspace.canonical_work_path" => Ok(Value::String(canonical_work_path(
            payload
                .get("local_path")
                .and_then(Value::as_str)
                .unwrap_or(""),
            payload
                .get("project_path")
                .and_then(Value::as_str)
                .unwrap_or(""),
            payload
                .get("repositories")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]),
        ))),
        "runtime_and_workspace.execution_root_snapshot" => {
            Ok(Value::Array(execution_root_snapshot(
                payload
                    .get("policy")
                    .and_then(Value::as_object)
                    .unwrap_or(&empty_map),
                payload
                    .get("repositories")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]),
            )))
        }
        "runtime_and_workspace.announce_restored_checkout_text" => {
            Ok(Value::String(announce_restored_checkout_text(
                payload
                    .get("workspace")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                payload
                    .get("restored")
                    .and_then(Value::as_object)
                    .unwrap_or(&empty_map),
            )))
        }
        "runtime_and_workspace.checkpoint_roots_without_workspaces_filter" => Ok(Value::Array(
            checkpoint_roots_without_workspaces_filter(
                payload
                    .get("paths_info")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]),
                payload.get("receipt").unwrap_or(&Value::Null),
            )
            .into_iter()
            .map(Value::String)
            .collect(),
        )),
        "runtime_and_workspace.parse_verifier_command" => Ok(parse_verifier_command(
            payload.get("command").and_then(Value::as_str).unwrap_or(""),
            payload.get("cwd").and_then(Value::as_str).unwrap_or(""),
            payload
                .get("metadata")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map),
        )),
        "runtime_and_workspace.build_worker_verification_entry" => {
            let argv: Vec<String> = payload
                .get("argv")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            Ok(build_worker_verification_entry(
                &argv,
                payload
                    .get("resolved_cwd")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                payload
                    .get("repositories")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]),
                payload.get("task_id").and_then(Value::as_str).unwrap_or(""),
                as_int_like(payload.get("owner_user_id")).unwrap_or(0),
            ))
        }
        "runtime_and_workspace.normalize_settlement_receipt" => normalize_settlement_receipt(
            payload
                .get("row")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map),
            payload.get("result").unwrap_or(&Value::Null),
        ),
        "runtime_and_workspace.map_absolute_workspace_path" => {
            Ok(Value::String(map_absolute_workspace_path(
                payload.get("value").and_then(Value::as_str).unwrap_or(""),
                payload
                    .get("resolved_target")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                payload
                    .get("rows")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]),
                &string_set_from(payload.get("forbidden_roots")),
            )))
        }
        "runtime_and_workspace.map_namespaced_workspace_path" => map_namespaced_workspace_path(
            payload.get("value").and_then(Value::as_str).unwrap_or(""),
            payload
                .get("roots")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map),
            payload
                .get("rows")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]),
            &string_set_from(payload.get("forbidden_roots")),
        )
        .map(Value::String),
        "runtime_and_workspace.stream_occurrence_signature" => Ok(stream_occurrence_signature(
            payload.get("tool_call").unwrap_or(&Value::Null),
            payload.get("caller_authority").unwrap_or(&Value::Null),
            payload
                .get("caller_error")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        )),
        "runtime_and_workspace.has_executable_target" => Ok(Value::Bool(has_executable_target(
            payload.get("fn_name").and_then(Value::as_str).unwrap_or(""),
            payload
                .get("fn_args")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map),
            payload
                .get("local_file_fetch")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            payload
                .get("rewrite_filter")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        ))),
        "runtime_and_workspace.normalize_image_result" => Ok(normalize_image_result(
            payload.get("content").unwrap_or(&Value::Null),
        )),
        "runtime_and_workspace.extract_web_search_batch_specs" => {
            Ok(extract_web_search_batch_specs(
                payload
                    .get("fn_args")
                    .and_then(Value::as_object)
                    .unwrap_or(&empty_map),
            ))
        }
        "runtime_and_workspace.extract_fetch_url_targets" => {
            Ok(Value::Array(extract_fetch_url_targets(
                payload
                    .get("fn_args")
                    .and_then(Value::as_object)
                    .unwrap_or(&empty_map),
            )))
        }
        "runtime_and_workspace.build_superseded_round_meta" => Ok(build_superseded_round_meta(
            payload
                .get("tool_name")
                .and_then(Value::as_str)
                .unwrap_or(""),
            payload.get("query").and_then(Value::as_str).unwrap_or(""),
            payload
                .get("floor_retry_adopted")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        )),
        "runtime_and_workspace.format_fetch_content_part" => {
            Ok(Value::String(format_fetch_content_part(
                payload.get("url").and_then(Value::as_str).unwrap_or(""),
                payload
                    .get("page_content")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                as_int_like(payload.get("filtered_chars")).unwrap_or(0),
                payload
                    .get("browser_status_unknown")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            )))
        }
        "runtime_and_workspace.is_background_command_id" => Ok(Value::Bool(
            is_background_command_id(payload.get("value").unwrap_or(&Value::Null)),
        )),
        "runtime_and_workspace.build_command_snapshot" => Ok(build_command_snapshot(
            payload
                .get("command_id")
                .and_then(Value::as_str)
                .unwrap_or(""),
            payload
                .get("state")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map),
            payload.get("conv_id").and_then(Value::as_str).unwrap_or(""),
            payload
                .get("launch_task_id")
                .and_then(Value::as_str)
                .unwrap_or(""),
            payload
                .get("finished")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            as_finite_f64(payload.get("now")).unwrap_or(0.0),
        )),
        "runtime_and_workspace.wrap_for_record" => Ok(Value::String(wrap_for_record(
            payload.get("command").and_then(Value::as_str).unwrap_or(""),
            payload
                .get("stdout_path")
                .and_then(Value::as_str)
                .unwrap_or(""),
            payload
                .get("stderr_path")
                .and_then(Value::as_str)
                .unwrap_or(""),
            payload
                .get("exit_path")
                .and_then(Value::as_str)
                .unwrap_or(""),
        ))),
        "runtime_and_workspace.extract_runner_observation" => Ok(extract_runner_observation(
            payload.get("result").and_then(Value::as_str).unwrap_or(""),
            payload.get("status").unwrap_or(&Value::Null),
        )),
        "runtime_and_workspace.select_prune_finished_ids" => Ok(Value::Array(
            select_prune_finished_ids(
                payload
                    .get("entries")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]),
                as_int_like(payload.get("capacity")).unwrap_or(0).max(0) as usize,
            )
            .into_iter()
            .map(Value::String)
            .collect(),
        )),
        "runtime_and_workspace.compute_delivery_retry_backoff" => {
            Ok(compute_delivery_retry_backoff(
                as_int_like(payload.get("prev_attempts")).unwrap_or(0),
                as_finite_f64(payload.get("now_mono")).unwrap_or(0.0),
            ))
        }
        "runtime_and_workspace.withheld_redaction_message" => {
            Ok(Value::String(withheld_redaction_message(
                payload.get("kind").and_then(Value::as_str).unwrap_or(""),
                payload.get("detail").and_then(Value::as_str).unwrap_or(""),
            )))
        }
        "runtime_and_workspace.valid_histogram" => Ok(Value::Bool(valid_histogram(
            payload.get("row").unwrap_or(&Value::Null),
        ))),
        "runtime_and_workspace.valid_control_result" => Ok(Value::Bool(valid_control_result(
            payload.get("method").and_then(Value::as_str).unwrap_or(""),
            payload.get("result").unwrap_or(&Value::Null),
            &string_set_from(payload.get("owner_methods")),
            &string_set_from(payload.get("manual_detect_result_fields")),
            as_int_like(payload.get("manual_detect_result_max"))
                .unwrap_or(0)
                .max(0) as usize,
        ))),
        "runtime_and_workspace.valid_control_request" => Ok(Value::Bool(valid_control_request(
            payload.get("request").unwrap_or(&Value::Null),
            payload.get("format").and_then(Value::as_str).unwrap_or(""),
            &string_set_from(payload.get("methods")),
            &string_set_from(payload.get("owner_methods")),
            &string_set_from(payload.get("request_fields")),
            &string_set_from(payload.get("manual_detect_fields")),
            as_int_like(payload.get("manual_detect_task_id_max"))
                .unwrap_or(0)
                .max(0) as usize,
            as_int_like(payload.get("manual_detect_param_id_max"))
                .unwrap_or(0)
                .max(0) as usize,
            as_int_like(payload.get("max_response_len"))
                .unwrap_or(0)
                .max(0) as usize,
        ))),
        "runtime_and_workspace.validate_control_endpoint" => {
            Ok(Value::Bool(validate_control_endpoint(
                payload.get("endpoint").unwrap_or(&Value::Null),
                payload.get("format").and_then(Value::as_str).unwrap_or(""),
            )))
        }
        "runtime_and_workspace.turn_snapshot_is_native" => turn_snapshot_is_native(
            payload
                .get("messages")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]),
        )
        .map(Value::Bool),
        "runtime_and_workspace.build_turn_compaction_payload" => build_turn_compaction_payload(
            payload.get("conv_id").and_then(Value::as_str).unwrap_or(""),
            payload
                .get("current_messages")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]),
            payload
                .get("compacted_messages")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]),
            payload
                .get("before_projections")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map),
            payload
                .get("after_projections")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map),
            payload.get("summary_projection").unwrap_or(&Value::Null),
            as_int_like(payload.get("expected_revision")).unwrap_or(0),
            payload
                .get("command_id")
                .and_then(Value::as_str)
                .unwrap_or(""),
            as_int_like(payload.get("user_id")).unwrap_or(0),
        ),
        "runtime_and_workspace.archive_summary_update_digest" => {
            Ok(Value::String(archive_summary_update_digest(
                payload.get("summary").and_then(Value::as_str).unwrap_or(""),
                payload.get("receipt"),
                payload.get("post_messages"),
            )))
        }
        "runtime_and_workspace.parse_external_runtime" => Ok(parse_external_runtime(
            payload.get("config").unwrap_or(&Value::Null),
        )),
        "runtime_and_workspace.external_runtime_error_envelope_spec" => {
            Ok(external_runtime_error_envelope_spec(
                payload.get("kind").and_then(Value::as_str).unwrap_or(""),
            ))
        }
        "runtime_and_workspace.extract_turn_prompt_and_handoff" => {
            Ok(extract_turn_prompt_and_handoff(
                payload
                    .get("messages")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]),
            ))
        }
        "runtime_and_workspace.map_external_runtime_error" => Ok(map_external_runtime_error(
            payload.get("kind").and_then(Value::as_str).unwrap_or(""),
            payload.get("message").and_then(Value::as_str).unwrap_or(""),
        )),
        "runtime_and_workspace.check_external_runtime_interactive_only" => {
            Ok(Value::Bool(check_external_runtime_interactive_only(
                payload
                    .get("config")
                    .and_then(Value::as_object)
                    .unwrap_or(&empty_map),
                payload
                    .get("is_child")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                payload
                    .get("transient")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            )))
        }
        "runtime_and_workspace.inherit_child_config" => Ok(inherit_child_config(
            payload
                .get("parent_config")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map),
            payload.get("overrides").and_then(Value::as_object),
        )),
        "runtime_and_workspace.delegated_tool_discovery_policy" => {
            let initial_vec: Option<Vec<String>> = payload
                .get("initial_names")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                });
            Ok(delegated_tool_discovery_policy(
                payload
                    .get("source")
                    .and_then(Value::as_object)
                    .unwrap_or(&empty_map),
                &string_set_from(payload.get("names")),
                &string_set_from(payload.get("direct_candidates")),
                &string_set_from(payload.get("parent_names")),
                initial_vec.as_deref(),
                &string_set_from(payload.get("direct_names")),
            ))
        }
        "runtime_and_workspace.filter_child_checkpoint_messages" => {
            filter_child_checkpoint_messages(
                payload.get("checkpoint_messages").unwrap_or(&Value::Null),
                payload.get("mailbox_key").and_then(Value::as_str),
            )
            .map(Value::Array)
        }
        "runtime_and_workspace.build_child_objective_content" => {
            Ok(Value::String(build_child_objective_content(
                payload
                    .get("objective")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                payload.get("context").and_then(Value::as_str).unwrap_or(""),
                payload
                    .get("output_contract")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
            )))
        }
        "runtime_and_workspace.build_child_worker_policy_text" => {
            Ok(Value::String(build_child_worker_policy_text(
                payload
                    .get("role_policy")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                payload
                    .get("team_guidance")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
            )))
        }
        "runtime_and_workspace.extract_image_gen_history" => {
            Ok(Value::Array(extract_image_gen_history(
                payload
                    .get("messages")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]),
                payload
                    .get("tool_rounds")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]),
            )))
        }
        "runtime_and_workspace.build_generate_image_success_payload" => {
            Ok(build_generate_image_success_payload(
                payload.get("prompt").and_then(Value::as_str).unwrap_or(""),
                payload
                    .get("aspect_ratio")
                    .and_then(Value::as_str)
                    .unwrap_or("1:1"),
                payload
                    .get("resolution")
                    .and_then(Value::as_str)
                    .unwrap_or("1K"),
                payload
                    .get("model_used")
                    .and_then(Value::as_str)
                    .unwrap_or("?"),
                payload
                    .get("image_mode")
                    .and_then(Value::as_str)
                    .unwrap_or("generate"),
                payload
                    .get("source_display_url")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                payload
                    .get("data_uri")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                payload
                    .get("text_response")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                payload
                    .get("saved_url")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                payload
                    .get("project_save_path")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                payload
                    .get("output_path")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                payload
                    .get("project_enabled")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                payload
                    .get("svg_saved_url")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                payload
                    .get("svg_project_path")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                payload
                    .get("svg_failed")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                as_int_like(payload.get("retries_429")).unwrap_or(0),
                payload
                    .get("thumb_data_uri")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                payload
                    .get("thumb_mime")
                    .and_then(Value::as_str)
                    .unwrap_or("image/png"),
                as_int_like(payload.get("orig_bytes")).unwrap_or(0),
                as_int_like(payload.get("thumb_bytes")).unwrap_or(0),
                payload
                    .get("compression_applied")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            ))
        }
        "runtime_and_workspace.format_waiting_inputs" => Ok(Value::Array(format_waiting_inputs(
            payload
                .get("pending_items")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]),
            payload
                .get("committed")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]),
            payload
                .get("arrived")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]),
            as_int_like(payload.get("preview_chars"))
                .unwrap_or(200)
                .max(0) as usize,
        ))),
        "runtime_and_workspace.build_chat_config" => Ok(build_chat_config(
            payload.get("model").and_then(Value::as_str).unwrap_or(""),
            payload.get("config").unwrap_or(&Value::Null),
            payload.get("max_tokens").unwrap_or(&Value::Null),
            payload.get("temperature").unwrap_or(&Value::Null),
            payload.get("tools").unwrap_or(&Value::Null),
            payload.get("response_format").unwrap_or(&Value::Null),
            payload.get("thinking_depth").unwrap_or(&Value::Null),
            payload.get("user").and_then(Value::as_str).unwrap_or(""),
        )),
        "runtime_and_workspace.evaluate_queue_phase" => Ok(evaluate_queue_phase(
            payload.get("snapshot").unwrap_or(&Value::Null),
            payload.get("previous_signature").unwrap_or(&Value::Null),
        )),
        "runtime_and_workspace.build_cache_exchange_record" => Ok(build_cache_exchange_record(
            payload
                .get("task_meta")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map),
            payload.get("task_id").unwrap_or(&Value::Null),
            payload.get("round_ordinal").unwrap_or(&Value::Null),
            payload
                .get("usage_meta")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map),
            payload
                .get("receipt")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map),
            payload
                .get("exchange")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map),
            &string_set_from(payload.get("frame_kinds")),
            &string_set_from(payload.get("full_reasons")),
            &string_set_from(payload.get("frame_encodings")),
        )),
        "runtime_and_workspace.validate_pending_tool_calls" => validate_pending_tool_calls(
            payload.get("state").unwrap_or(&Value::Null),
            payload
                .get("require_write_file")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        )
        .map(Value::Array),
        "runtime_and_workspace.build_file_recovery_occurrences" => build_file_recovery_occurrences(
            payload.get("state").unwrap_or(&Value::Null),
            payload
                .get("references")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]),
        )
        .map(Value::Array),
        "runtime_and_workspace.task_lifetime_matches" => Ok(Value::Bool(task_lifetime_matches(
            payload
                .get("task_meta")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map),
            payload.get("transient").unwrap_or(&Value::Null),
        ))),
        "runtime_and_workspace.compile_native_http_policy" => compile_native_http_policy(
            payload
                .get("defaults")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map),
            payload.get("overrides").unwrap_or(&Value::Null),
        ),
        "runtime_and_workspace.compile_native_resources" => compile_native_resources(
            payload.get("configuration").unwrap_or(&Value::Null),
            payload.get("capacity").unwrap_or(&Value::Null),
            as_int_like(payload.get("configuration_bytes")).unwrap_or(0),
            as_int_like(payload.get("frame_bytes")).unwrap_or(0),
        ),
        "runtime_and_workspace.update_native_progress_batch" => Ok(update_native_progress_batch(
            payload.get("batch").unwrap_or(&Value::Null),
            as_int_like(payload.get("round_num")).unwrap_or(0),
            payload.get("digest").and_then(Value::as_str),
            payload.get("signature").and_then(Value::as_str),
            as_int_like(payload.get("feedback_bytes"))
                .unwrap_or(0)
                .max(0) as usize,
        )),
        "runtime_and_workspace.degraded_persistent_event" => Ok(degraded_persistent_event(
            payload
                .get("event")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map),
            payload.get("reason").and_then(Value::as_str).unwrap_or(""),
        )),
        "runtime_and_workspace.evaluate_mcp_image_precheck" => Ok(evaluate_mcp_image_precheck(
            as_int_like(payload.get("index")).unwrap_or(0).max(0) as usize,
            as_int_like(payload.get("total_payloads"))
                .unwrap_or(0)
                .max(0) as usize,
            payload.get("payload").unwrap_or(&Value::Null),
            payload
                .get("source_tool")
                .and_then(Value::as_str)
                .unwrap_or(""),
            payload
                .get("tool_call_id")
                .and_then(Value::as_str)
                .unwrap_or(""),
            payload
                .get("has_owner")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            as_int_like(payload.get("existing_images_count"))
                .unwrap_or(0)
                .max(0) as usize,
            as_int_like(payload.get("max_images_per_turn"))
                .unwrap_or(0)
                .max(0) as usize,
            as_int_like(payload.get("max_image_bytes"))
                .unwrap_or(0)
                .max(0) as usize,
        )),
        _ => {
            if let Some(res) = crate::deep_runtime_workspace::dispatch(op, payload)? {
                return Ok(res);
            }
            if let Some(res) = crate::deep_costs_lifecycle::dispatch_runtime(op, payload)? {
                return Ok(res);
            }
            Err(RpcError::value_error(format!(
                "unknown runtime_and_workspace op: {op}"
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persist_filename_and_friendly_label_match_python() {
        assert_eq!(
            describe_persist_filename("/tmp/search_toolu_019Yqeh_9_AI_Model_2026.txt"),
            Some(("web_search".to_string(), "AI Model 2026".to_string()))
        );
        assert_eq!(
            describe_persist_filename("get_conversation_abc123.txt"),
            Some(("get_conversation".to_string(), String::new()))
        );
        assert_eq!(
            persist_friendly_label("web_search", "AI Model 2026"),
            "web search result — \"AI Model 2026\""
        );
        assert_eq!(
            persist_friendly_label("fetch_url", "https://example.com"),
            "fetched page — https://example.com"
        );
    }

    #[test]
    fn uuidv5_matches_python_namespace_url() {
        // Verified against Python: str(uuid.uuid5(uuid.NAMESPACE_URL, ...))
        assert_eq!(
            uuidv5_namespace_url("https://example.com"),
            "4fd35a71-71ef-5a55-a9d9-aa75c889a6d0"
        );
        assert_eq!(
            uuidv5_namespace_url("tofu:manual-compaction:cmd-1"),
            "55c8c84f-057e-528e-bc63-7dd601766e7b"
        );
    }

    #[test]
    fn shlex_quote_and_split_and_verifier_work() {
        assert_eq!(shlex_quote("simple/path.log"), "simple/path.log");
        assert_eq!(shlex_quote("a b'c"), "'a b'\"'\"'c'");
        assert_eq!(
            shlex_split("pytest -k 'foo bar' tests/a.py").unwrap(),
            vec!["pytest", "-k", "foo bar", "tests/a.py"]
        );
        let parsed = parse_verifier_command(
            "cd pkg && pytest -q",
            "/repo",
            json!({"exitCode": 0}).as_object().unwrap(),
        );
        assert_eq!(parsed["cwd"], "/repo/pkg");
        assert_eq!(parsed["argv"], json!(["pytest", "-q"]));
    }

    #[test]
    fn background_id_and_wrap_match_contract() {
        assert!(is_background_command_id(&json!("bg_0123456789ab")));
        assert!(!is_background_command_id(&json!("bg_0123456789AB")));
        let wrapped = wrap_for_record("echo hi", "/a/stdout.log", "/a/err log", "/a/exit");
        assert!(wrapped.contains("2> '/a/err log'"));
    }
}
