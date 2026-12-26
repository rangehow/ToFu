//! Pure-Rust run-command fast-path parsers, trash wrapper, snapshot target
//! filtering/diffing, credential redaction, output formatting, and grep
//! hardening (`packages/tofu-project/src`).

use base64::Engine as _;
use regex::Regex;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::OnceLock;

use crate::command_heredoc;
use crate::output_clean;
use crate::shell_lex;
use crate::shlex_compat;

const DIR_SHORT_FLAGS: &str = "aAFlh1";
const DIR_LONG_FLAGS: &[&str] = &[
    "--all",
    "--almost-all",
    "--classify",
    "--group-directories-first",
    "--human-readable",
];
const LS_EXECUTABLES: &[&str] = &["ls", "/bin/ls", "/usr/bin/ls"];
const FIND_EXECUTABLES: &[&str] = &["find", "/bin/find", "/usr/bin/find"];
const GREP_HARDEN_BINARIES: &[&str] = &["grep", "egrep", "fgrep"];

fn py_exec_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^python(?:\d+(?:\.\d+)*)?(?:\.exe)?$").expect("py exec"))
}

fn rm_token_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(^|[|&;]|\s)rm(\s|$)").expect("rm token"))
}

fn timeout_short_s_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?m)(?:^|[\s,])-s(?:[\s,=]|$)").expect("timeout -s"))
}

fn timeout_short_k_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?m)(?:^|[\s,])-k(?:[\s,=]|$)").expect("timeout -k"))
}

pub fn looks_like_python_command(command: &str) -> bool {
    let Ok(tokens) = shlex_compat::shlex_split(command.trim()) else {
        return false;
    };
    let Some(first) = tokens.first() else {
        return false;
    };
    let base = shlex_compat::posix_basename(first);
    py_exec_re().is_match(base)
}

pub fn has_dynamic_shell_syntax(source: &str) -> bool {
    let chars: Vec<char> = source.chars().collect();
    let mut in_single = false;
    let mut in_double = false;
    let mut index = 0usize;
    while index < chars.len() {
        let ch = chars[index];
        if ch == '\\' && !in_single && index + 1 < chars.len() {
            index += 2;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
        } else if ch == '"' && !in_single {
            in_double = !in_double;
        } else if (!in_single && matches!(ch, '$' | '`'))
            || (!in_single
                && !in_double
                && (matches!(ch, '\n' | '\r') || ";&|<>(){}*?[]#".contains(ch)))
        {
            return true;
        }
        index += 1;
    }
    false
}

pub fn safe_fast_path_relative_path(path: &str) -> Option<String> {
    if path.is_empty()
        || Path::new(path).is_absolute()
        || path.starts_with('~')
        || path.replace('\\', "/").split('/').any(|p| p == "..")
    {
        return None;
    }
    Some(path.to_owned())
}

pub fn parse_safe_directory_listing_command(command: &str) -> Option<Value> {
    let source = command.trim();
    if source.is_empty() || has_dynamic_shell_syntax(source) {
        return None;
    }
    let tokens = shlex_compat::shlex_split(source).ok()?;
    if tokens.is_empty() || !LS_EXECUTABLES.contains(&tokens[0].as_str()) {
        return None;
    }
    let mut paths: Vec<String> = Vec::new();
    let mut show_hidden = false;
    let mut options_done = false;
    for token in &tokens[1..] {
        if !options_done && token == "--" {
            options_done = true;
            continue;
        }
        if !options_done && token.starts_with("--") {
            let (option, sep, value) = match token.split_once('=') {
                Some((o, v)) => (o, true, v),
                None => (token.as_str(), false, ""),
            };
            if option == "--color" && (!sep || matches!(value, "always" | "auto" | "never")) {
                continue;
            }
            if !DIR_LONG_FLAGS.contains(&option) || sep {
                return None;
            }
            if matches!(option, "--all" | "--almost-all") {
                show_hidden = true;
            }
            continue;
        }
        if !options_done && token.starts_with('-') && token != "-" {
            let flags = &token[1..];
            if flags.is_empty() || flags.chars().any(|f| !DIR_SHORT_FLAGS.contains(f)) {
                return None;
            }
            if flags.contains('a') || flags.contains('A') {
                show_hidden = true;
            }
            continue;
        }
        paths.push(token.clone());
    }
    if paths.len() > 1 {
        return None;
    }
    let raw_path = paths.first().map(String::as_str).unwrap_or(".");
    let path = safe_fast_path_relative_path(raw_path)?;
    Some(json!({"path": path, "show_hidden": show_hidden}))
}

fn is_dash_int(tok: &str) -> bool {
    tok.len() > 1 && tok.starts_with('-') && tok[1..].chars().all(|c| c.is_ascii_digit())
}

pub fn parse_find_tail_ops(tail_segments: &[String]) -> Option<Vec<Value>> {
    let mut ops = Vec::new();
    for segment in tail_segments {
        if has_dynamic_shell_syntax(segment) {
            return None;
        }
        let tokens = shlex_compat::shlex_split(segment.trim()).ok()?;
        if tokens.is_empty() {
            return None;
        }
        let head = tokens[0].rsplit('/').next().unwrap_or("");
        let args = &tokens[1..];
        if head == "head" {
            let mut count: i64 = 10;
            let mut index = 0usize;
            while index < args.len() {
                let tok = &args[index];
                if tok == "-n"
                    && index + 1 < args.len()
                    && !args[index + 1].trim_start_matches('-').is_empty()
                    && args[index + 1]
                        .trim_start_matches('-')
                        .chars()
                        .all(|c| c.is_ascii_digit())
                {
                    count = args[index + 1].parse::<i64>().ok()?;
                    index += 2;
                    continue;
                }
                if let Some(rest) = tok.strip_prefix("-n") {
                    if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) {
                        count = rest.parse::<i64>().ok()?;
                        index += 1;
                        continue;
                    }
                }
                if is_dash_int(tok) {
                    count = tok[1..].parse::<i64>().ok()?;
                    index += 1;
                    continue;
                }
                return None;
            }
            ops.push(json!(["head", count]));
        } else if head == "wc" && args.len() == 1 && args[0] == "-l" {
            ops.push(json!(["wc"]));
        } else if head == "sort" && args.is_empty() {
            ops.push(json!(["sort"]));
        } else {
            return None;
        }
    }
    Some(ops)
}

pub fn parse_safe_file_find_command(command: &str) -> Option<Value> {
    let source = command.trim();
    if source.is_empty() {
        return None;
    }
    let spans = shell_lex::split_pipeline_spans(source, false);
    if spans.is_empty() {
        return None;
    }
    let find_source = source[spans[0].0..spans[0].1].trim();
    let tail_ops = if spans.len() > 1 {
        let tail_segments: Vec<String> = spans[1..]
            .iter()
            .map(|&(s, e)| source[s..e].to_owned())
            .collect();
        Some(parse_find_tail_ops(&tail_segments)?)
    } else {
        None
    };
    if has_dynamic_shell_syntax(find_source) {
        return None;
    }
    let tokens = shlex_compat::shlex_split(find_source).ok()?;
    if tokens.is_empty() || !FIND_EXECUTABLES.contains(&tokens[0].as_str()) {
        return None;
    }
    let mut index = 1usize;
    let mut raw_path = ".";
    if index < tokens.len() && !tokens[index].starts_with('-') {
        raw_path = &tokens[index];
        index += 1;
    }
    let path = safe_fast_path_relative_path(raw_path)?;

    let mut patterns: Vec<String> = Vec::new();
    let mut case_modes: BTreeSet<bool> = BTreeSet::new();
    let mut entry_type = "any";
    let mut max_depth: Option<usize> = None;
    let mut min_depth: usize = 0;
    let mut saw_predicate = false;
    let mut pending_union = false;

    while index < tokens.len() {
        let token = &tokens[index];
        if token == "-name" || token == "-iname" {
            if index + 1 >= tokens.len() {
                return None;
            }
            let pattern = &tokens[index + 1];
            if pattern.is_empty() || pattern.contains('/') || pattern.contains('\\') {
                return None;
            }
            patterns.push(pattern.clone());
            case_modes.insert(token == "-name");
            saw_predicate = true;
            pending_union = false;
            index += 2;
            continue;
        }
        if token == "-o" {
            if !saw_predicate || pending_union {
                return None;
            }
            if index + 2 >= tokens.len()
                || (tokens[index + 1] != "-name" && tokens[index + 1] != "-iname")
            {
                return None;
            }
            pending_union = true;
            index += 1;
            continue;
        }
        if token == "-type" {
            if entry_type != "any" || index + 1 >= tokens.len() {
                return None;
            }
            entry_type = match tokens[index + 1].as_str() {
                "f" => "f",
                "d" => "d",
                _ => return None,
            };
            index += 2;
            continue;
        }
        if token == "-maxdepth" || token == "-mindepth" {
            if index + 1 >= tokens.len()
                || tokens[index + 1].is_empty()
                || !tokens[index + 1].chars().all(|c| c.is_ascii_digit())
            {
                return None;
            }
            let val = tokens[index + 1].parse::<usize>().ok()?;
            if token == "-maxdepth" {
                if max_depth.is_some() {
                    return None;
                }
                max_depth = Some(val);
            } else {
                if min_depth != 0 {
                    return None;
                }
                min_depth = val;
            }
            index += 2;
            continue;
        }
        if token == "-print" && index == tokens.len() - 1 {
            index += 1;
            continue;
        }
        return None;
    }

    if pending_union || case_modes.len() > 1 {
        return None;
    }
    if let Some(md) = max_depth {
        if md < min_depth {
            return None;
        }
    }
    let case_sensitive = case_modes.into_iter().next().unwrap_or(true);
    let remote_safe = patterns.len() <= 1
        && entry_type == "f"
        && max_depth.is_none()
        && min_depth == 0
        && tail_ops.is_none();
    let final_patterns = if patterns.is_empty() {
        vec!["*".to_owned()]
    } else {
        patterns
    };
    let primary_pattern = final_patterns[0].clone();
    let tail_ops_objects: Option<Vec<Value>> = tail_ops.as_ref().map(|ops| {
        ops.iter()
            .filter_map(|op| {
                let arr = op.as_array()?;
                match arr.first()?.as_str()? {
                    "head" => Some(json!({"op": "head", "n": arr.get(1).and_then(Value::as_i64).unwrap_or(10)})),
                    "sort" => Some(json!({"op": "sort"})),
                    "wc" => Some(json!({"op": "wc_l"})),
                    _ => None,
                }
            })
            .collect()
    });
    Some(json!({
        "path": path,
        "root": path,
        "patterns": final_patterns,
        "pattern": primary_pattern,
        "case_sensitive": case_sensitive,
        "entry_type": entry_type,
        "max_depth": max_depth,
        "min_depth": min_depth,
        "tail": tail_ops,
        "tail_ops": tail_ops_objects.unwrap_or_default(),
        "max_results": 500,
        "remote_safe": remote_safe,
    }))
}

pub fn parse_timeout_help_args(help_text: &str) -> Vec<String> {
    let mut args = Vec::new();
    if help_text.contains("--verbose") {
        args.push("--verbose".to_owned());
    }
    if help_text.contains("--signal") {
        args.push("--signal=TERM".to_owned());
    } else if timeout_short_s_re().is_match(help_text) {
        args.push("-s".to_owned());
        args.push("TERM".to_owned());
    }
    if help_text.contains("--kill-after") {
        args.push("--kill-after=2s".to_owned());
    } else if timeout_short_k_re().is_match(help_text) {
        args.push("-k".to_owned());
        args.push("2s".to_owned());
    }
    args
}

pub fn trash_workspace_root(cwd: &str) -> String {
    if cwd.is_empty() || !Path::new(cwd).is_absolute() {
        return cwd.to_owned();
    }
    let mut d = shlex_compat::posix_normpath(cwd);
    loop {
        if Path::new(&d).join(".git").exists() {
            return d;
        }
        let parent = shlex_compat::posix_dirname(&d);
        if parent == d {
            return cwd.to_owned();
        }
        d = parent;
    }
}

pub fn maybe_wrap_rm_with_trash(
    command: &str,
    cwd: &str,
    trash_dirname: &str,
    ttl_days: i64,
    enabled: bool,
) -> String {
    if !enabled || command.is_empty() {
        return command.to_owned();
    }
    if !rm_token_re().is_match(command) {
        return command.to_owned();
    }
    if command.contains(trash_dirname) {
        return command.to_owned();
    }
    let trash_base = trash_workspace_root(cwd);
    let base_or_dot = if trash_base.is_empty() {
        "."
    } else {
        trash_base.as_str()
    };
    let trash_root = shlex_compat::posix_join(base_or_dot, trash_dirname);
    let mut ws = if !trash_base.is_empty() && Path::new(&trash_base).is_absolute() {
        Some(shlex_compat::posix_normpath(&trash_base))
    } else {
        None
    };
    if ws.as_deref() == Some("/") {
        ws = None;
    }
    let trash_root_q = shlex_compat::shlex_quote(&trash_root);
    let prune = if ttl_days > 0 {
        format!(
            "find {trash_root_q} -mindepth 1 -maxdepth 1 -type d -mtime +{ttl_days} -exec rm -rf -- {{}} + 2>/dev/null; "
        )
    } else {
        String::new()
    };
    let outside_branch = if let Some(ref ws_str) = ws {
        let real = shlex_compat::posix_realpath(ws_str);
        let ws_q = shlex_compat::shlex_quote(ws_str);
        let real_q = shlex_compat::shlex_quote(&real);
        format!(
            "_ws={ws_q}; _ws_r={real_q}; case \"$_a\" in /*) _p=$_a;; *) _p=${{PWD:+$PWD/}}$_a;; esac; _rp=$(readlink -m -- \"$_p\" 2>/dev/null || readlink -f -- \"$_p\" 2>/dev/null || printf '%s' \"$_p\"); case \"$_rp/\" in \"$_ws\"/*|\"$_ws_r\"/*) ;; /*) command rm $_cflags -- \"$_a\" || _rc=$?; continue;; esac; "
        )
    } else {
        String::new()
    };
    let body = format!(
        "{prune}rm() {{ _tr={trash_root_q}; _td=; _rc=0; _rec=0; _frc=0; _dir=0; _end=0; _cflags=; for _a in \"$@\"; do if [ \"$_end\" -eq 0 ]; then case \"$_a\" in --) _end=1; continue;; --recursive) _rec=1; _cflags=\"$_cflags -r\"; continue;; --force) _frc=1; _cflags=\"$_cflags -f\"; continue;; --dir) _dir=1; _cflags=\"$_cflags -d\"; continue;; -*) case \"$_a\" in *[rR]*) _rec=1; _cflags=\"$_cflags -r\";; esac; case \"$_a\" in *f*) _frc=1; _cflags=\"$_cflags -f\";; esac; case \"$_a\" in *d*) _dir=1; _cflags=\"$_cflags -d\";; esac; continue;; esac; fi; if [ ! -e \"$_a\" ] && [ ! -L \"$_a\" ]; then if [ \"$_frc\" -eq 0 ]; then printf \"rm: cannot remove '%s': No such file or directory\\n\" \"$_a\" >&2; _rc=1; fi; continue; fi; _b=$_a; while [ \"${{_b%/}}\" != \"$_b\" ] && [ -n \"${{_b%/}}\" ]; do _b=${{_b%/}}; done; case \"/$_b\" in */.|*/..) printf \"rm: refusing to remove '.' or '..' directory: skipping '%s'\\n\" \"$_a\" >&2; _rc=1; continue;; esac; if [ -d \"$_a\" ] && [ ! -L \"$_a\" ] && [ \"$_rec\" -eq 0 ] && [ \"$_dir\" -eq 0 ]; then printf \"rm: cannot remove '%s': Is a directory\\n\" \"$_a\" >&2; _rc=1; continue; fi; {outside_branch}if [ -d \"$_a\" ] && [ ! -L \"$_a\" ] && [ -f \"$_a/CACHEDIR.TAG\" ]; then command rm $_cflags -- \"$_a\" || _rc=$?; continue; fi; if [ -z \"$_td\" ]; then _td=\"$_tr/$(date +%Y%m%d_%H%M%S_%N)\"; mkdir -p -- \"$_td\" || {{ _rc=1; continue; }}; [ -f \"$_tr/.gitignore\" ] || printf \"*\\n\" > \"$_tr/.gitignore\" 2>/dev/null; fi; _rel=${{_a#/}}; [ -n \"$_rel\" ] || _rel=root; mkdir -p -- \"$_td/$(dirname -- \"$_rel\")\" || {{ _rc=1; continue; }}; if ! mv -- \"$_a\" \"$_td/$_rel\"; then _rc=1; fi; done; return $_rc; }}; {command}"
    );
    body
}

pub fn snapshot_scope_rel_targets(
    write_targets: &[Value],
    max_targets: usize,
) -> Option<Vec<String>> {
    if write_targets.is_empty() || write_targets.len() > max_targets {
        return None;
    }
    let mut clean: BTreeSet<String> = BTreeSet::new();
    for item in write_targets {
        let mut value = item.as_str()?.to_owned();
        if value.is_empty() || value.chars().count() > 4096 {
            return None;
        }
        if value.starts_with('"') || value.starts_with('\'') {
            let first = value.chars().next()?;
            if value.len() < 2 || !value.ends_with(first) {
                return None;
            }
            value = value[1..value.len() - 1].to_owned();
        }
        if value.chars().any(|c| "*?[$`~{}\\\0\n\r\"'".contains(c)) {
            return None;
        }
        let normalized = shlex_compat::posix_normpath(&value);
        if Path::new(&normalized).is_absolute()
            || normalized == "."
            || normalized == ".."
            || normalized.starts_with("../")
        {
            return None;
        }
        clean.insert(normalized);
    }
    Some(clean.into_iter().collect())
}

pub fn diff_snapshots(
    before: &BTreeMap<String, Value>,
    before_complete: bool,
    after: &BTreeMap<String, Value>,
    after_complete: bool,
) -> Vec<Value> {
    let mut all_paths: BTreeSet<&String> = BTreeSet::new();
    all_paths.extend(before.keys());
    all_paths.extend(after.keys());
    let mut changes = Vec::new();
    for rel in all_paths {
        let in_b = before.get(rel);
        let in_a = after.get(rel);
        match (in_b, in_a) {
            (None, Some(_)) if before_complete => {
                changes.push(json!({"rel_path": rel, "change_type": "created"}));
            }
            (Some(_), None) if after_complete => {
                changes.push(json!({"rel_path": rel, "change_type": "deleted"}));
            }
            (Some(bv), Some(av)) if bv != av => {
                changes.push(json!({"rel_path": rel, "change_type": "modified"}));
            }
            _ => {}
        }
    }
    changes
}

pub fn display_command(command: &str) -> String {
    let text = command.trim();
    let (first_line, has_more) = match text.split_once('\n') {
        Some((f, _)) => (f, true),
        None => (text, false),
    };
    let mut display = first_line.trim_end().to_owned();
    if has_more {
        display.push_str(" …");
    }
    if display.chars().count() > 200 {
        let prefix: String = display.chars().take(200).collect();
        display = format!("{prefix}…");
    }
    display
}

pub fn redact_text(text: &str, pairs: &[(String, String)]) -> String {
    let mut out = text.to_owned();
    for (val, marker) in pairs {
        if !val.is_empty() {
            out = out.replace(val.as_str(), marker.as_str());
        }
    }
    out
}

pub fn redact_stream_feed_bytes(
    pending: &[u8],
    chunk: &[u8],
    pairs: &[(Vec<u8>, Vec<u8>)],
) -> (Vec<u8>, Vec<u8>) {
    let mut data = Vec::with_capacity(pending.len() + chunk.len());
    data.extend_from_slice(pending);
    data.extend_from_slice(chunk);
    for (val, marker) in pairs {
        if val.is_empty() {
            continue;
        }
        data = replace_bytes(&data, val, marker);
    }
    let size = data.len();
    let mut keep = 0usize;
    for (val, _) in pairs {
        if val.is_empty() {
            continue;
        }
        let start = size.saturating_sub(val.len().saturating_sub(1));
        let first = val[0];
        let mut pos = start;
        while pos < size {
            if let Some(rel) = data[pos..].iter().position(|&b| b == first) {
                let p = pos + rel;
                if val.starts_with(&data[p..]) {
                    keep = keep.max(size - p);
                    break;
                }
                pos = p + 1;
            } else {
                break;
            }
        }
    }
    let split = size - keep;
    (data[..split].to_vec(), data[split..].to_vec())
}

pub fn redact_stream_feed_text(
    pending: &str,
    chunk: &str,
    pairs: &[(String, String)],
) -> (String, String) {
    let mut data = String::with_capacity(pending.len() + chunk.len());
    data.push_str(pending);
    data.push_str(chunk);
    for (val, marker) in pairs {
        if !val.is_empty() {
            data = data.replace(val.as_str(), marker.as_str());
        }
    }
    let chars: Vec<char> = data.chars().collect();
    let size = chars.len();
    let mut keep = 0usize;
    for (val, _) in pairs {
        let vchars: Vec<char> = val.chars().collect();
        if vchars.is_empty() {
            continue;
        }
        let start = size.saturating_sub(vchars.len().saturating_sub(1));
        let first = vchars[0];
        let mut pos = start;
        while pos < size {
            if let Some(rel) = chars[pos..].iter().position(|&c| c == first) {
                let p = pos + rel;
                if vchars.starts_with(&chars[p..]) {
                    keep = keep.max(size - p);
                    break;
                }
                pos = p + 1;
            } else {
                break;
            }
        }
    }
    let split = size - keep;
    let emitted: String = chars[..split].iter().collect();
    let next_pending: String = chars[split..].iter().collect();
    (emitted, next_pending)
}

pub fn leading_fragment_bytes(data: &[u8], pairs: &[(Vec<u8>, Vec<u8>)]) -> usize {
    if data.is_empty() {
        return 0;
    }
    let mut keep = 0usize;
    let first = data[0];
    for (val, _) in pairs {
        if val.len() <= 1 {
            continue;
        }
        let mut pos = 1usize;
        while pos < val.len() {
            if let Some(rel) = val[pos..].iter().position(|&b| b == first) {
                let p = pos + rel;
                let rest = &val[p..];
                if data.starts_with(rest) || rest.starts_with(data) {
                    keep = keep.max(rest.len().min(data.len()));
                    break;
                }
                pos = p + 1;
            } else {
                break;
            }
        }
    }
    keep
}

pub fn redact_cut_bytes(
    head: &[u8],
    tail: &[u8],
    pairs: &[(Vec<u8>, Vec<u8>)],
) -> (Vec<u8>, Vec<u8>) {
    let (h_emitted, _) = redact_stream_feed_bytes(&[], head, pairs);
    let (mut t_emitted, t_rem) = redact_stream_feed_bytes(&[], tail, pairs);
    t_emitted.extend_from_slice(&t_rem);
    let cut = leading_fragment_bytes(&t_emitted, pairs);
    (h_emitted, t_emitted[cut..].to_vec())
}

/// Credential redaction pairs derived from the exact injected values.
///
/// Returns `(text_pairs, b64_pairs)`:
/// - `text_pairs` is `(value, marker)` ordered longest value first (stable
///   length ordering, then value ordering) so overlapping values redact
///   deterministically.
/// - `b64_pairs` is the same pair encoded as standard base64 of the raw
///   UTF-8 bytes, the transport form the byte-stream redactor consumes.
///
/// `(text_pairs, b64_pairs)` from [`credential_pairs`].
pub type CredentialPairs = (Vec<(String, String)>, Vec<(String, String)>);

pub fn credential_pairs(markers: &HashMap<String, String>) -> CredentialPairs {
    let mut pairs: Vec<(String, String)> = markers
        .iter()
        .map(|(value, marker)| (value.clone(), marker.clone()))
        .collect();
    pairs.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(&b.0)));
    let b64_pairs = pairs
        .iter()
        .map(|(value, marker)| {
            (
                base64::engine::general_purpose::STANDARD.encode(value.as_bytes()),
                base64::engine::general_purpose::STANDARD.encode(marker.as_bytes()),
            )
        })
        .collect();
    (pairs, b64_pairs)
}

/// Bounded command-output capture with exact-value redaction before the cut.
///
/// The head keeps the first 3/4 of the limit and the tail the last 1/4; once
/// the redacted stream exceeds the limit, `render` inserts one truncation
/// marker carrying the total byte count. Redaction runs before the head/tail
/// cut, so the cut can never split a credential value. A held-back redaction
/// fragment is part of `render`'s output even when the capture is truncated,
/// because it is the end of the observed stream so far.
pub struct BoundedCapture {
    limit: usize,
    head_limit: usize,
    tail_limit: usize,
    head: Vec<u8>,
    tail: Vec<u8>,
    total: usize,
    pending: Vec<u8>,
    pairs: Vec<(Vec<u8>, Vec<u8>)>,
}

impl BoundedCapture {
    pub fn new(limit: usize, pairs: Vec<(Vec<u8>, Vec<u8>)>) -> Self {
        let limit = limit.max(1);
        let head_limit = limit * 3 / 4;
        let tail_limit = (limit - head_limit).max(1);
        Self {
            limit,
            head_limit,
            tail_limit,
            head: Vec::new(),
            tail: Vec::new(),
            total: 0,
            pending: Vec::new(),
            pairs,
        }
    }

    pub fn append(&mut self, chunk: &[u8]) {
        let (mut data, pending) = redact_stream_feed_bytes(&self.pending, chunk, &self.pairs);
        self.pending = pending;
        if data.is_empty() {
            return;
        }
        self.total += data.len();
        let room = self.head_limit.saturating_sub(self.head.len());
        if room > 0 {
            let take = room.min(data.len());
            self.head.extend_from_slice(&data[..take]);
            data.drain(..take);
        }
        if !data.is_empty() {
            self.tail.extend_from_slice(&data);
            if self.tail.len() > self.tail_limit {
                let excess = self.tail.len() - self.tail_limit;
                self.tail.drain(..excess);
            }
        }
    }

    pub fn render(&self) -> Vec<u8> {
        let mut out = Vec::new();
        if self.total <= self.limit {
            out.extend_from_slice(&self.head);
            out.extend_from_slice(&self.tail);
        } else {
            out.extend_from_slice(&self.head);
            out.extend_from_slice(
                format!(
                    "\n\n… [stream capture truncated: {} bytes total] …\n\n",
                    format_with_commas(self.total)
                )
                .as_bytes(),
            );
            out.extend_from_slice(&self.tail);
        }
        out.extend_from_slice(&self.pending);
        out
    }
}

fn group_warning_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\n\[(warning process-group-[a-z-]+: [^\n]*)\]\z").expect("group warning")
    })
}

fn terminal_trailer_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?:\n\[Command (?:timed out|aborted by user|interrupted by [^\n]+)\])?\n\[exit code: -?[0-9]{1,10}\]\s*\z",
        )
        .expect("terminal trailer")
    })
}

/// Detach the process-group warnings that precede a result's terminal trailer.
///
/// Warnings stay ordered as emitted; the trailer (status plus exit code) is
/// preserved verbatim and stays end-anchored, so every result parser keeps
/// working after the warnings are removed.
pub fn split_group_warnings(result: &str) -> (String, Vec<String>) {
    let Some(trailer) = terminal_trailer_re().find(result) else {
        return (result.to_owned(), Vec::new());
    };
    let trailer_text = &result[trailer.start()..];
    let mut body = result[..trailer.start()].to_owned();
    let mut warnings = Vec::new();
    while let Some(found) = group_warning_re().captures(&body) {
        let whole = found.get(0).expect("whole warning");
        let warning = found.get(1).expect("warning text");
        warnings.insert(0, warning.as_str().to_owned());
        body.truncate(whole.start());
    }
    (format!("{body}{trailer_text}"), warnings)
}

/// The typed warning a process group's unfinished retirement leaves on a result.
pub fn format_retirement_incomplete(pgid: i64) -> String {
    format!(
        "warning process-group-retirement-incomplete: processes of this command's \
process group {pgid} were still running after SIGTERM and SIGKILL, for example \
blocked in uninterruptible I/O on a network filesystem. The result above is \
unchanged. They exit when that wait ends and stay recorded for retirement; list \
them with `pgrep -a -g {pgid}` before relying on files they hold."
    )
}

/// Replace one verbatim original body with the prepared network-probe plan.
///
/// A trusted adapter wrapper is only rewritten when its original body occurs
/// exactly once; drift or ambiguous embedding keeps the command unchanged
/// (`None`). Without an original body the planned source is authoritative.
pub fn network_probe_execution_source(
    command: &str,
    original: Option<&str>,
    planned: &str,
) -> Option<String> {
    let Some(original) = original else {
        return Some(planned.to_owned());
    };
    if original.is_empty() {
        return if command.is_empty() {
            Some(planned.to_owned())
        } else {
            None
        };
    }
    if command.matches(original).count() != 1 {
        return None;
    }
    Some(command.replacen(original, planned, 1))
}

fn replace_bytes(haystack: &[u8], needle: &[u8], replacement: &[u8]) -> Vec<u8> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return haystack.to_vec();
    }
    let mut out = Vec::with_capacity(haystack.len());
    let mut i = 0usize;
    while i <= haystack.len() - needle.len() {
        if &haystack[i..i + needle.len()] == needle {
            out.extend_from_slice(replacement);
            i += needle.len();
        } else {
            out.push(haystack[i]);
            i += 1;
        }
    }
    out.extend_from_slice(&haystack[i..]);
    out
}

fn format_with_commas(n: usize) -> String {
    let s = n.to_string();
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (idx, &b) in bytes.iter().enumerate() {
        if idx > 0 && (bytes.len() - idx) % 3 == 0 {
            out.push(',');
        }
        out.push(b as char);
    }
    out
}

pub fn format_run_output(
    command: &str,
    stdout_in: &str,
    stderr_in: &str,
    exit_code: i64,
    timed_out: bool,
    aborted: bool,
    interrupted_by: &str,
    notices: &[String],
    max_output: usize,
    redact_pairs: &[(String, String)],
) -> String {
    let stdout = if redact_pairs.is_empty() {
        stdout_in.to_owned()
    } else {
        redact_text(stdout_in, redact_pairs)
    };
    let stderr = if redact_pairs.is_empty() {
        stderr_in.to_owned()
    } else {
        redact_text(stderr_in, redact_pairs)
    };
    let mut output_parts = String::new();
    let has_stdout = !stdout.trim().is_empty();
    let has_stderr = !stderr.trim().is_empty();
    if has_stdout {
        output_parts.push_str(&stdout);
    }
    if has_stderr {
        if has_stdout {
            output_parts.push_str("\n[stderr]\n");
            output_parts.push_str(&stderr);
        } else {
            output_parts.push_str(&stderr);
        }
    }
    let mut output = output_clean::clean_command_output(output_parts.trim());
    let out_chars: Vec<char> = output.chars().collect();
    if out_chars.len() > max_output {
        let head_size = max_output * 3 / 4;
        let tail_size = max_output / 4;
        let head: String = out_chars[..head_size].iter().collect();
        let tail: String = out_chars[out_chars.len() - tail_size..].iter().collect();
        output = format!(
            "{head}\n\n… [output truncated: {} chars total] …\n\n{tail}",
            format_with_commas(out_chars.len())
        );
    }
    let mut result_text = format!("$ {}\n", display_command(command));
    if !output.is_empty() {
        result_text.push_str(&output);
        result_text.push('\n');
    }
    for notice in notices {
        result_text.push_str(&format!("\n[{notice}]"));
    }
    if !interrupted_by.is_empty() {
        result_text.push_str(&format!(
            "\n[Command interrupted by {interrupted_by}]\n[exit code: -1]"
        ));
    } else if aborted {
        result_text.push_str("\n[Command aborted by user]\n[exit code: -1]");
    } else if timed_out {
        result_text.push_str("\n[Command timed out]\n[exit code: -1]");
    } else {
        result_text.push_str(&format!("\n[exit code: {exit_code}]"));
    }
    result_text
}

fn py_single_repr(s: &str) -> String {
    if !s.contains('\'') {
        let escaped = s
            .replace('\\', "\\\\")
            .replace('\n', "\\n")
            .replace('\r', "\\r")
            .replace('\t', "\\t");
        format!("'{escaped}'")
    } else {
        format!("{s:?}")
    }
}

pub fn format_invalid_cwd_error(
    base: &str,
    command: &str,
    abs_base: &str,
    registered: &[(String, String, String)], // (label, raw_path, abs_path)
) -> String {
    let mut guidance = String::new();
    if !registered.is_empty() {
        let mut best_owner: Option<(&str, &str)> = None;
        for (label, raw_path, abs_path) in registered {
            let trimmed = abs_path.trim_end_matches('/');
            let is_rel = abs_base == trimmed
                || (!trimmed.is_empty() && abs_base.starts_with(&format!("{trimmed}/")))
                || (trimmed.is_empty() && abs_path == "/" && abs_base.starts_with('/'));
            if is_rel
                && best_owner
                    .map(|(_, prev)| raw_path.len() > prev.len())
                    .unwrap_or(true)
            {
                best_owner = Some((label.as_str(), raw_path.as_str()));
            }
        }
        if let Some((label, raw_path)) = best_owner {
            guidance.push_str(&format!(
                "\nResolved workspace root: {label} ({}).",
                py_single_repr(raw_path)
            ));
        }
        guidance.push_str("\nRegistered roots:");
        for (label, raw_path, _) in registered.iter().take(8) {
            guidance.push_str(&format!("\n  {label}: {}", py_single_repr(raw_path)));
        }
        if registered.len() > 8 {
            guidance.push_str(&format!(
                "\n  ... {} more registered roots.",
                registered.len() - 8
            ));
        }
        guidance.push_str(
            "\nKeep the historical repository identity; do not append its path to another root.",
        );
    }
    format!(
        "$ {command}\n\nError: the command directory {} does not exist or is not a directory. Command was not started. No fallback directory was used.{guidance}",
        py_single_repr(base)
    )
}

pub fn maybe_harden_grep_command(command: &str, ignore_dirs: &[String]) -> String {
    if command.is_empty() || shell_lex::has_unquoted_shell_metachars(command) {
        return command.to_owned();
    }
    let Some(text) = command_heredoc::command_rewrite_text(command) else {
        return command.to_owned();
    };
    if shell_lex::split_pipeline_spans(&text.view, false).len() != 1 {
        return command.to_owned();
    }
    let Ok(tokens) = shlex_compat::shlex_split(&text.view) else {
        return command.to_owned();
    };
    let Some(head) = tokens.first() else {
        return command.to_owned();
    };
    let head_base = shlex_compat::posix_basename(head);
    if !GREP_HARDEN_BINARIES.contains(&head_base) {
        return command.to_owned();
    }
    let mut has_recursive = false;
    let mut has_i = false;
    let mut has_color = false;
    let mut has_exclude_dirs: BTreeSet<String> = BTreeSet::new();
    for tok in &tokens[1..] {
        if !tok.starts_with('-') {
            continue;
        }
        if matches!(
            tok.as_str(),
            "-r" | "-R" | "--recursive" | "--dereference-recursive"
        ) {
            has_recursive = true;
            continue;
        }
        if tok.starts_with('-') && !tok.starts_with("--") && tok.len() > 1 {
            for ch in tok[1..].chars() {
                if matches!(ch, 'r' | 'R') {
                    has_recursive = true;
                }
                if ch == 'I' {
                    has_i = true;
                }
            }
        }
        if tok == "-I" {
            has_i = true;
        }
        if tok.starts_with("--color") {
            has_color = true;
        }
        if tok.starts_with("--exclude-dir") {
            if let Some((_, val)) = tok.split_once('=') {
                has_exclude_dirs.insert(val.trim_matches(['\'', '"']).to_owned());
            }
        }
    }
    if !has_recursive {
        return command.to_owned();
    }
    let mut inject = Vec::new();
    if !has_i {
        inject.push("-I".to_owned());
    }
    if !has_color {
        inject.push("--color=never".to_owned());
    }
    let mut sorted_dirs = ignore_dirs.to_vec();
    sorted_dirs.sort();
    for d in sorted_dirs {
        if !has_exclude_dirs.contains(&d) {
            inject.push(format!("--exclude-dir={d}"));
        }
    }
    if inject.is_empty() {
        return command.to_owned();
    }
    let stripped = text.view.trim_start();
    let leading = text.view.len() - stripped.len();
    let bytes = stripped.as_bytes();
    let mut end = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    while end < bytes.len() {
        let ch = bytes[end];
        if ch == b'\\' && !in_single && end + 1 < bytes.len() {
            end += 2;
            continue;
        }
        if ch == b'\'' && !in_double {
            in_single = !in_single;
        } else if ch == b'"' && !in_single {
            in_double = !in_double;
        } else if !in_single && !in_double && (ch as char).is_ascii_whitespace() {
            break;
        }
        end += 1;
    }
    let split_at = leading + end;
    format!(
        "{} {}{}",
        &command[..split_at],
        inject.join(" "),
        &command[split_at..]
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fast_path_ls_and_find_and_redaction() {
        let ls = parse_safe_directory_listing_command("ls -la src").unwrap();
        assert_eq!(ls["path"], "src");
        assert_eq!(ls["show_hidden"], true);

        let fnd =
            parse_safe_file_find_command("find lib -name '*.py' -type f | head -n 5").unwrap();
        assert_eq!(fnd["path"], "lib");
        assert_eq!(fnd["patterns"], json!(["*.py"]));
        assert_eq!(fnd["tail"], json!([["head", 5]]));

        let pairs = vec![(
            "SECRET123".to_owned(),
            "[redacted credential: API]".to_owned(),
        )];
        let (e1, p1) = redact_stream_feed_text("", "tok=SECR", &pairs);
        assert_eq!(e1, "tok=");
        assert_eq!(p1, "SECR");
        let (e2, p2) = redact_stream_feed_text(&p1, "ET123!", &pairs);
        assert_eq!(e2, "[redacted credential: API]!");
        assert_eq!(p2, "");
    }

    #[test]
    fn bounded_capture_bounds_and_marks_truncation() {
        let mut capture = BoundedCapture::new(10, Vec::new());
        capture.append(b"0123456789");
        assert_eq!(capture.render(), b"0123456789");

        capture.append(b"abc");
        let out = String::from_utf8(capture.render()).unwrap();
        assert_eq!(
            out,
            "0123456\n\n… [stream capture truncated: 13 bytes total] …\n\nabc"
        );
    }

    #[test]
    fn bounded_capture_redacts_before_the_cut() {
        let pairs = vec![(
            b"SECRET123".to_vec(),
            b"[redacted credential: API]".to_vec(),
        )];
        let mut capture = BoundedCapture::new(100, pairs.clone());
        capture.append(b"tok=SECR");
        capture.append(b"ET123!");
        assert_eq!(capture.render(), b"tok=[redacted credential: API]!");

        // The value straddles the head/tail cut: no fragment may survive.
        let mut capture = BoundedCapture::new(40, pairs);
        capture.append(b"x".repeat(28).as_slice());
        capture.append(b"SECRET123");
        capture.append(b"y".repeat(80).as_slice());
        let rendered = String::from_utf8(capture.render()).unwrap();
        let total = 28 + "[redacted credential: API]".len() + 80;
        assert!(rendered.contains(&format!("[stream capture truncated: {total} bytes total]")));
        for start in 0..=3 {
            let fragment = &"SECRET123"[start..start + 5];
            assert!(
                !rendered.contains(fragment),
                "secret fragment {fragment} survived"
            );
        }
    }

    #[test]
    fn group_warnings_split_from_the_terminal_trailer() {
        let result = "out\n[warning process-group-retirement-incomplete: x]\n\
[warning process-group-lingering-stopped: y]\n[exit code: 1]";
        let (body, warnings) = split_group_warnings(result);
        assert_eq!(body, "out\n[exit code: 1]");
        assert_eq!(
            warnings,
            vec![
                "warning process-group-retirement-incomplete: x",
                "warning process-group-lingering-stopped: y"
            ]
        );

        let timed_out = "out\n[warning process-group-lingering-stopped: y]\n\
[Command timed out]\n[exit code: -1]\n";
        let (body, warnings) = split_group_warnings(timed_out);
        assert_eq!(body, "out\n[Command timed out]\n[exit code: -1]\n");
        assert_eq!(warnings, vec!["warning process-group-lingering-stopped: y"]);

        assert_eq!(
            split_group_warnings("plain output"),
            ("plain output".to_owned(), Vec::new())
        );
    }

    #[test]
    fn retirement_incomplete_warning_names_the_group() {
        let text = format_retirement_incomplete(4242);
        assert!(text.starts_with("warning process-group-retirement-incomplete: "));
        assert!(text.contains("process group 4242"));
        assert!(text.contains("`pgrep -a -g 4242`"));
        assert!(text.ends_with("before relying on files they hold."));
    }

    #[test]
    fn credential_pairs_order_longest_first_and_encode_bytes() {
        let mut markers = HashMap::new();
        markers.insert("SHORT".to_owned(), "[redacted credential: A]".to_owned());
        markers.insert(
            "LONGSECRET".to_owned(),
            "[redacted credential: B]".to_owned(),
        );
        let (text_pairs, b64_pairs) = credential_pairs(&markers);
        assert_eq!(text_pairs[0].0, "LONGSECRET");
        assert_eq!(text_pairs[1].0, "SHORT");
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(&b64_pairs[0].0)
            .unwrap();
        assert_eq!(decoded, b"LONGSECRET");
        let decoded_marker = base64::engine::general_purpose::STANDARD
            .decode(&b64_pairs[0].1)
            .unwrap();
        assert_eq!(decoded_marker, b"[redacted credential: B]");
    }

    #[test]
    fn network_probe_source_only_replaces_one_verbatim_body() {
        assert_eq!(
            network_probe_execution_source("echo X", None, "curl -q X"),
            Some("curl -q X".to_owned())
        );
        assert_eq!(
            network_probe_execution_source("echo X", Some("X"), "Y"),
            Some("echo Y".to_owned())
        );
        assert_eq!(network_probe_execution_source("X X", Some("X"), "Y"), None);
        assert_eq!(
            network_probe_execution_source("echo X", Some("Y"), "Z"),
            None
        );
        assert_eq!(
            network_probe_execution_source("", Some(""), "Y"),
            Some("Y".to_owned())
        );
        assert_eq!(network_probe_execution_source("echo", Some(""), "Y"), None);
    }
}
