#![forbid(unsafe_code)]
//! Pure-Rust golden-document corpus hashing, normalization, manifest validation,
//! and structural/numeric/bytes/raster comparison engine.

use crate::error::{RpcError, RpcResult};
use regex::Regex;
use serde::Serialize;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs::File;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

const BLOB_KEY: &str = "$blob";

fn font_url_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"url\('file://[^']*'\)").expect("valid font url regex"))
}

fn map_io_err(path: &Path, err: io::Error) -> RpcError {
    let msg = format!("{}: {err}", path.display());
    match err.kind() {
        io::ErrorKind::NotFound => RpcError::file_not_found(msg),
        io::ErrorKind::PermissionDenied => RpcError::permission_error(msg),
        _ => RpcError::os_error(msg),
    }
}

pub fn sha256_file(path: &Path) -> RpcResult<String> {
    let mut file = File::open(path).map_err(|e| map_io_err(path, e))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65_536];
    loop {
        let n = file.read(&mut buf).map_err(|e| map_io_err(path, e))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

fn walk_tree_files(root: &Path, current: &Path, out: &mut Vec<String>) -> RpcResult<()> {
    let mut entries: Vec<_> = std::fs::read_dir(current)
        .map_err(|e| map_io_err(current, e))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| map_io_err(current, e))?;
    entries.sort_by_key(|e| e.file_name());

    let mut subdirs = Vec::new();
    for entry in entries {
        let path = entry.path();
        let ft = entry.file_type().map_err(|e| map_io_err(&path, e))?;
        if path.is_dir() {
            if !ft.is_symlink() {
                subdirs.push(path);
            }
        } else {
            let rel = path
                .strip_prefix(root)
                .map_err(|e| RpcError::os_error(format!("relpath error: {e}")))?;
            let rel_posix = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            out.push(rel_posix);
        }
    }
    for subdir in subdirs {
        walk_tree_files(root, &subdir, out)?;
    }
    Ok(())
}

pub fn tree_files(root: &Path) -> RpcResult<Vec<String>> {
    let mut found = Vec::new();
    if root.is_dir() {
        walk_tree_files(root, root, &mut found)?;
    }
    found.sort();
    Ok(found)
}

pub fn tree_digest(path: &Path) -> RpcResult<(String, u64)> {
    if path.is_file() {
        let digest = sha256_file(path)?;
        let size = std::fs::metadata(path)
            .map_err(|e| map_io_err(path, e))?
            .len();
        return Ok((digest, size));
    }
    let mut hasher = Sha256::new();
    let mut size: u64 = 0;
    for rel in tree_files(path)? {
        let full = path.join(&rel);
        let file_digest = sha256_file(&full)?;
        hasher.update(format!("{rel}\0{file_digest}\n").as_bytes());
        size += std::fs::metadata(&full)
            .map_err(|e| map_io_err(&full, e))?
            .len();
    }
    Ok((hex::encode(hasher.finalize()), size))
}

fn sort_json_keys(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let sorted: BTreeMap<&String, &Value> = map.iter().collect();
            let mut out = Map::with_capacity(map.len());
            for (k, v) in sorted {
                out.insert(k.clone(), sort_json_keys(v));
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(sort_json_keys).collect()),
        other => other.clone(),
    }
}

pub fn canonical_json(value: &Value) -> RpcResult<String> {
    let sorted = sort_json_keys(value);
    let mut buf = Vec::new();
    let formatter = serde_json::ser::PrettyFormatter::with_indent(b" ");
    let mut serializer = serde_json::Serializer::with_formatter(&mut buf, formatter);
    sorted
        .serialize(&mut serializer)
        .map_err(|e| RpcError::value_error(format!("canonical_json failed: {e}")))?;
    buf.push(b'\n');
    String::from_utf8(buf).map_err(|e| RpcError::value_error(format!("utf8 error: {e}")))
}

fn read_json_file(path: &Path) -> RpcResult<Value> {
    let raw = std::fs::read_to_string(path).map_err(|e| map_io_err(path, e))?;
    serde_json::from_str(&raw)
        .map_err(|e| RpcError::value_error(format!("invalid json in {}: {e}", path.display())))
}

fn write_json_file(path: &Path, value: &Value) -> RpcResult<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|e| map_io_err(parent, e))?;
        }
    }
    let encoded = canonical_json(value)?;
    std::fs::write(path, encoded.as_bytes()).map_err(|e| map_io_err(path, e))
}

// ── Exact CPython fnmatch.fnmatchcase semantics ──────────────────────────

#[derive(Debug, Clone)]
enum PatternToken {
    Star,
    AnyChar,
    Literal(char),
    CharClass {
        negated: bool,
        ranges: Vec<(char, char)>,
    },
}

fn parse_fnmatch_tokens(pattern: &str) -> Vec<PatternToken> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '*' => {
                if !matches!(tokens.last(), Some(PatternToken::Star)) {
                    tokens.push(PatternToken::Star);
                }
                i += 1;
            }
            '?' => {
                tokens.push(PatternToken::AnyChar);
                i += 1;
            }
            '[' => {
                let mut j = i + 1;
                if j < chars.len() && chars[j] == '!' {
                    j += 1;
                }
                if j < chars.len() && chars[j] == ']' {
                    j += 1;
                }
                while j < chars.len() && chars[j] != ']' {
                    j += 1;
                }
                if j >= chars.len() {
                    tokens.push(PatternToken::Literal('['));
                    i += 1;
                } else {
                    let mut inner_start = i + 1;
                    let negated = if inner_start < j && chars[inner_start] == '!' {
                        inner_start += 1;
                        true
                    } else {
                        false
                    };
                    let slice = &chars[inner_start..j];
                    let mut ranges = Vec::new();
                    let mut k = 0;
                    while k < slice.len() {
                        if k + 2 < slice.len() && slice[k + 1] == '-' {
                            ranges.push((slice[k], slice[k + 2]));
                            k += 3;
                        } else {
                            ranges.push((slice[k], slice[k]));
                            k += 1;
                        }
                    }
                    tokens.push(PatternToken::CharClass { negated, ranges });
                    i = j + 1;
                }
            }
            ch => {
                tokens.push(PatternToken::Literal(ch));
                i += 1;
            }
        }
    }
    tokens
}

fn token_matches(token: &PatternToken, ch: char) -> bool {
    match token {
        PatternToken::Star => true,
        PatternToken::AnyChar => true,
        PatternToken::Literal(expected) => *expected == ch,
        PatternToken::CharClass { negated, ranges } => {
            let hit = ranges.iter().any(|(lo, hi)| ch >= *lo && ch <= *hi);
            hit ^ *negated
        }
    }
}

pub fn fnmatchcase(name: &str, pattern: &str) -> bool {
    let tokens = parse_fnmatch_tokens(pattern);
    let chars: Vec<char> = name.chars().collect();
    let (mut ti, mut ci) = (0usize, 0usize);
    let mut star_ti: Option<usize> = None;
    let mut star_ci: usize = 0;

    while ci < chars.len() {
        if ti < tokens.len() {
            match &tokens[ti] {
                PatternToken::Star => {
                    star_ti = Some(ti);
                    star_ci = ci;
                    ti += 1;
                    continue;
                }
                token if token_matches(token, chars[ci]) => {
                    ti += 1;
                    ci += 1;
                    continue;
                }
                _ => {}
            }
        }
        if let Some(st) = star_ti {
            star_ci += 1;
            ci = star_ci;
            ti = st + 1;
        } else {
            return false;
        }
    }
    while ti < tokens.len() && matches!(tokens[ti], PatternToken::Star) {
        ti += 1;
    }
    ti == tokens.len()
}

// ── Normalization ────────────────────────────────────────────────────────

fn lexical_abspath(raw: &str) -> PathBuf {
    let p = Path::new(raw);
    let joined = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(p)
    };
    let mut normalized = PathBuf::new();
    for comp in joined.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

fn python_realpath(raw: &str) -> PathBuf {
    let abs = lexical_abspath(raw);
    if let Ok(canon) = std::fs::canonicalize(&abs) {
        return canon;
    }
    let mut probe = abs.as_path();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    while let Some(parent) = probe.parent() {
        if let Some(name) = probe.file_name() {
            tail.push(name.to_os_string());
        }
        if let Ok(mut canon) = std::fs::canonicalize(parent) {
            for part in tail.into_iter().rev() {
                canon.push(part);
            }
            return canon;
        }
        probe = parent;
    }
    abs
}

pub fn normalize_strings(
    value: &Value,
    replacements: &[(String, String)],
    font_urls: bool,
) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                out.insert(k.clone(), normalize_strings(v, replacements, font_urls));
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(
            arr.iter()
                .map(|item| normalize_strings(item, replacements, font_urls))
                .collect(),
        ),
        Value::String(s) => {
            let mut text = s.clone();
            for (old, new) in replacements {
                if !old.is_empty() {
                    text = text.replace(old, new);
                }
            }
            if font_urls {
                text = font_url_re()
                    .replace_all(&text, "url('{font-file}')")
                    .into_owned();
            }
            Value::String(text)
        }
        other => other.clone(),
    }
}

pub fn drop_pointer(value: &Value, parts: &[&str]) -> Value {
    if parts.is_empty() {
        return value.clone();
    }
    let head = parts[0];
    let rest = &parts[1..];
    match value {
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                if fnmatchcase(k, head) {
                    if !rest.is_empty() {
                        out.insert(k.clone(), drop_pointer(v, rest));
                    }
                } else {
                    out.insert(k.clone(), v.clone());
                }
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(
            arr.iter()
                .enumerate()
                .map(|(i, v)| {
                    if fnmatchcase(&i.to_string(), head) {
                        drop_pointer(v, rest)
                    } else {
                        v.clone()
                    }
                })
                .collect(),
        ),
        other => other.clone(),
    }
}

pub fn normalize_result(result: &Value, out: &str, input_path: &str, tolerance: &Value) -> Value {
    let mut roots: Vec<(String, String)> = Vec::new();
    for (path, token) in [(out, "{out}"), (input_path, "{input}")] {
        let mut variants = BTreeSet::new();
        variants.insert(lexical_abspath(path).to_string_lossy().into_owned());
        variants.insert(python_realpath(path).to_string_lossy().into_owned());
        for variant in variants {
            roots.push((variant, token.to_string()));
        }
    }
    roots.sort_by_key(|a| std::cmp::Reverse(a.0.len()));

    let font_urls = tolerance
        .get("normalize")
        .and_then(Value::as_array)
        .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some("font-face-url")));
    let mut normalized = normalize_strings(result, &roots, font_urls);

    if let Some(ignores) = tolerance.get("ignore").and_then(Value::as_array) {
        for pat in ignores.iter().filter_map(Value::as_str) {
            let parts: Vec<&str> = pat.trim_matches('/').split('/').collect();
            normalized = drop_pointer(&normalized, &parts);
        }
    }
    normalized
}

// ── Python-compatible formatting helpers ─────────────────────────────────

fn py_type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) if n.is_i64() || n.is_u64() => "int",
        Value::Number(_) => "float",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

fn py_str_repr(s: &str) -> String {
    let use_double = s.contains('\'') && !s.contains('"');
    let quote = if use_double { '"' } else { '\'' };
    let mut out = String::with_capacity(s.len() + 2);
    out.push(quote);
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(quote);
            }
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

fn py_float_repr(f: f64) -> String {
    if f == 0.0 {
        return if f.is_sign_negative() {
            "-0.0".to_string()
        } else {
            "0.0".to_string()
        };
    }
    let abs = f.abs();
    if !(1e-4..1e16).contains(&abs) {
        let s = format!("{f:e}");
        if let Some((mantissa, exp)) = s.split_once('e') {
            let exp_i: i32 = exp.parse().unwrap_or(0);
            let sign = if exp_i < 0 { '-' } else { '+' };
            return format!("{mantissa}e{sign}{:02}", exp_i.abs());
        }
    }
    let s = serde_json::to_string(&f).unwrap_or_else(|_| f.to_string());
    if !s.contains('.') && !s.contains('e') && !s.contains('E') {
        format!("{s}.0")
    } else {
        s
    }
}

fn py_value_repr(value: &Value) -> String {
    match value {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(n) => {
            if n.is_i64() || n.is_u64() {
                n.to_string()
            } else {
                py_float_repr(n.as_f64().unwrap_or(0.0))
            }
        }
        Value::String(s) => py_str_repr(s),
        Value::Array(arr) => {
            let items: Vec<String> = arr.iter().map(py_value_repr).collect();
            format!("[{}]", items.join(", "))
        }
        Value::Object(map) => {
            let items: Vec<String> = map
                .iter()
                .map(|(k, v)| format!("{}: {}", py_str_repr(k), py_value_repr(v)))
                .collect();
            format!("{{{}}}", items.join(", "))
        }
    }
}

fn add_diff(diffs: &mut Vec<String>, pointer: &str, message: impl AsRef<str>) {
    let ptr = if pointer.is_empty() { "/" } else { pointer };
    diffs.push(format!("{ptr}: {}", message.as_ref()));
}

// ── Raster and recursive value comparison ────────────────────────────────

pub fn compare_raster(
    exp_path: &Path,
    act_path: &Path,
    rule: &Value,
    pointer: &str,
    diffs: &mut Vec<String>,
) -> RpcResult<()> {
    let exp_rgba = image::open(exp_path)
        .map_err(|e| RpcError::os_error(format!("cannot open raster {}: {e}", exp_path.display())))?
        .to_rgba8();
    let act_rgba = image::open(act_path)
        .map_err(|e| RpcError::os_error(format!("cannot open raster {}: {e}", act_path.display())))?
        .to_rgba8();
    let (ew, eh) = exp_rgba.dimensions();
    let (aw, ah) = act_rgba.dimensions();
    if (ew, eh) != (aw, ah) {
        add_diff(
            diffs,
            pointer,
            format!("raster size ({aw}, {ah}) != expected ({ew}, {eh})"),
        );
        return Ok(());
    }
    let pixel_threshold = rule
        .get("pixelThreshold")
        .and_then(Value::as_i64)
        .ok_or_else(|| RpcError::key_error("missing raster rule pixelThreshold"))?;
    let max_mean_val = rule
        .get("maxMeanAbsDiff")
        .ok_or_else(|| RpcError::key_error("missing raster rule maxMeanAbsDiff"))?;
    let max_mean = max_mean_val
        .as_f64()
        .ok_or_else(|| RpcError::type_error("maxMeanAbsDiff must be a number"))?;
    let max_fraction = rule
        .get("maxFractionOverThreshold")
        .and_then(Value::as_f64)
        .ok_or_else(|| RpcError::key_error("missing raster rule maxFractionOverThreshold"))?;

    let total_pixels = (ew as u64) * (eh as u64);
    if total_pixels == 0 {
        return Ok(());
    }
    let mut sum_abs: u64 = 0;
    let mut over: u64 = 0;
    for (ep, ap) in exp_rgba.pixels().zip(act_rgba.pixels()) {
        let dr = ep[0].abs_diff(ap[0]);
        let dg = ep[1].abs_diff(ap[1]);
        let db = ep[2].abs_diff(ap[2]);
        let da = ep[3].abs_diff(ap[3]);
        sum_abs += (dr as u64) + (dg as u64) + (db as u64) + (da as u64);
        let peak = dr.max(dg).max(db);
        if (peak as i64) > pixel_threshold {
            over += 1;
        }
    }
    let mean = (sum_abs as f64) / (4.0 * total_pixels as f64);
    let fraction = (over as f64) / (total_pixels as f64);
    if mean > max_mean || fraction > max_fraction {
        add_diff(
            diffs,
            pointer,
            format!(
                "raster mean |d|={mean:.3} (max {}), pixels over {pixel_threshold}: {:.4}% (max {:.2}%)",
                py_value_repr(max_mean_val),
                fraction * 100.0,
                max_fraction * 100.0
            ),
        );
    }
    Ok(())
}

struct CompareCtx<'a> {
    expected_dir: &'a str,
    actual_dir: &'a str,
    tolerance: &'a Value,
    rules: &'a Value,
}

struct CompareOut {
    diffs: Vec<String>,
    ooxml_pairs: Vec<[String; 3]>,
}

fn number_rule<'a>(tolerance: &'a Value, pointer: &str) -> Option<&'a Value> {
    let entries = tolerance.get("numbers")?.as_array()?;
    for entry in entries {
        if let Some(pat) = entry.get("path").and_then(Value::as_str) {
            if fnmatchcase(pointer, pat) {
                return Some(entry);
            }
        }
    }
    None
}

fn compare_value_rec(
    exp: &Value,
    act: &Value,
    pointer: &str,
    ctx: &CompareCtx<'_>,
    out: &mut CompareOut,
) -> RpcResult<()> {
    if let Some(exp_obj) = exp.as_object() {
        if let Some(exp_rel_val) = exp_obj.get(BLOB_KEY) {
            let exp_kind = exp_obj.get("kind").and_then(Value::as_str).unwrap_or("");
            let valid_act = act.as_object().is_some_and(|a| {
                a.get("kind").and_then(Value::as_str) == Some(exp_kind) && a.contains_key(BLOB_KEY)
            });
            if !valid_act {
                add_diff(
                    &mut out.diffs,
                    pointer,
                    format!("expected a {exp_kind} blob, got {}", py_type_name(act)),
                );
                return Ok(());
            }
            let act_obj = act.as_object().expect("checked object");
            let exp_rel = exp_rel_val.as_str().unwrap_or("");
            let act_rel = act_obj.get(BLOB_KEY).and_then(Value::as_str).unwrap_or("");
            let exp_path = Path::new(ctx.expected_dir).join(exp_rel);
            let act_path = Path::new(ctx.actual_dir).join(act_rel);
            if !act_path.is_file() {
                add_diff(
                    &mut out.diffs,
                    pointer,
                    format!("blob file {act_rel} missing"),
                );
                return Ok(());
            }
            match exp_kind {
                "raster" => {
                    let raster_rule = ctx
                        .rules
                        .get("raster")
                        .ok_or_else(|| RpcError::key_error("missing rules.raster"))?;
                    compare_raster(&exp_path, &act_path, raster_rule, pointer, &mut out.diffs)?;
                }
                "ooxml" => {
                    out.ooxml_pairs.push([
                        pointer.to_string(),
                        exp_path.to_string_lossy().into_owned(),
                        act_path.to_string_lossy().into_owned(),
                    ]);
                }
                other_kind => {
                    if sha256_file(&exp_path)? != sha256_file(&act_path)? {
                        add_diff(
                            &mut out.diffs,
                            pointer,
                            format!("{other_kind} blob bytes differ"),
                        );
                    }
                }
            }
            return Ok(());
        }

        let Some(act_obj) = act.as_object() else {
            add_diff(
                &mut out.diffs,
                pointer,
                format!("expected object, got {}", py_type_name(act)),
            );
            return Ok(());
        };
        let exp_keys: BTreeSet<&str> = exp_obj.keys().map(String::as_str).collect();
        let act_keys: BTreeSet<&str> = act_obj.keys().map(String::as_str).collect();
        for key in exp_keys.difference(&act_keys) {
            add_diff(&mut out.diffs, &format!("{pointer}/{key}"), "missing");
        }
        for key in act_keys.difference(&exp_keys) {
            add_diff(&mut out.diffs, &format!("{pointer}/{key}"), "unexpected");
        }
        for key in exp_keys.intersection(&act_keys) {
            compare_value_rec(
                &exp_obj[*key],
                &act_obj[*key],
                &format!("{pointer}/{key}"),
                ctx,
                out,
            )?;
        }
        return Ok(());
    }

    if let Some(exp_arr) = exp.as_array() {
        let Some(act_arr) = act.as_array() else {
            add_diff(
                &mut out.diffs,
                pointer,
                format!("expected array, got {}", py_type_name(act)),
            );
            return Ok(());
        };
        if exp_arr.len() != act_arr.len() {
            add_diff(
                &mut out.diffs,
                pointer,
                format!(
                    "array length {} != expected {}",
                    act_arr.len(),
                    exp_arr.len()
                ),
            );
        }
        for (idx, (e, a)) in exp_arr.iter().zip(act_arr.iter()).enumerate() {
            compare_value_rec(e, a, &format!("{pointer}/{idx}"), ctx, out)?;
        }
        return Ok(());
    }

    if exp.is_number() && act.is_number() {
        let limit_val = number_rule(ctx.tolerance, pointer)
            .and_then(|r| r.get("abs"))
            .or_else(|| ctx.rules.get("number").and_then(|r| r.get("abs")))
            .ok_or_else(|| RpcError::key_error("missing rules.number.abs"))?;
        let limit = limit_val
            .as_f64()
            .ok_or_else(|| RpcError::type_error("number tolerance abs must be a number"))?;
        let e = exp.as_f64().unwrap_or(0.0);
        let a = act.as_f64().unwrap_or(0.0);
        if (e - a).abs() > limit {
            add_diff(
                &mut out.diffs,
                pointer,
                format!(
                    "{} != expected {} (abs tolerance {})",
                    py_value_repr(act),
                    py_value_repr(exp),
                    py_value_repr(limit_val)
                ),
            );
        }
        return Ok(());
    }

    match (exp, act) {
        (Value::Null, Value::Null) => {}
        (Value::Bool(e), Value::Bool(a)) if e == a => {}
        (Value::String(e), Value::String(a)) if e == a => {}
        (Value::String(e), Value::String(a)) => {
            let exp_chars: Vec<char> = e.chars().collect();
            let act_chars: Vec<char> = a.chars().collect();
            let at = exp_chars
                .iter()
                .zip(act_chars.iter())
                .position(|(ec, ac)| ec != ac)
                .unwrap_or_else(|| exp_chars.len().min(act_chars.len()));
            let start = at.saturating_sub(30);
            let exp_slice: String = exp_chars[start..(at + 50).min(exp_chars.len())]
                .iter()
                .collect();
            let act_slice: String = act_chars[start..(at + 50).min(act_chars.len())]
                .iter()
                .collect();
            add_diff(
                &mut out.diffs,
                pointer,
                format!(
                    "text differs at char {at} (len {} vs {}): expected {} got {}",
                    act_chars.len(),
                    exp_chars.len(),
                    py_str_repr(&exp_slice),
                    py_str_repr(&act_slice)
                ),
            );
        }
        _ => {
            add_diff(
                &mut out.diffs,
                pointer,
                format!("{} != expected {}", py_value_repr(act), py_value_repr(exp)),
            );
        }
    }
    Ok(())
}

// ── Corpus model & manifest validation ───────────────────────────────────

fn collect_blobs(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            if let Some(rel) = map.get(BLOB_KEY).and_then(Value::as_str) {
                out.push(rel.to_string());
                return;
            }
            for item in map.values() {
                collect_blobs(item, out);
            }
        }
        Value::Array(arr) => {
            for item in arr {
                collect_blobs(item, out);
            }
        }
        _ => {}
    }
}

fn case_paths(case: &Value, private_root: &str, corpus: &str) -> RpcResult<(String, String)> {
    let visibility = case
        .get("visibility")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::key_error("case missing visibility"))?;
    let input = case
        .get("input")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::key_error("case missing input"))?;
    let id = case
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::key_error("case missing id"))?;
    let base = if visibility == "public" {
        Path::new(corpus)
    } else {
        Path::new(private_root)
    };
    let input_path = base.join(input).to_string_lossy().into_owned();
    let expected_dir = base
        .join("expected")
        .join(id)
        .to_string_lossy()
        .into_owned();
    Ok((input_path, expected_dir))
}

fn availability(case: &Value, private_root: &str, corpus: &str) -> RpcResult<Option<String>> {
    let (input_path, expected_root) = case_paths(case, private_root, corpus)?;
    let input_p = Path::new(&input_path);
    if !input_p.exists() {
        return Ok(Some(format!("input absent ({input_path})")));
    }
    let (digest, _size) = tree_digest(input_p)?;
    let expected_input_sha = case
        .get("inputSha256")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::key_error("case missing inputSha256"))?;
    if digest != expected_input_sha {
        return Ok(Some(format!(
            "input sha256 {digest} != manifest {expected_input_sha}"
        )));
    }
    let ops = case
        .get("operations")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::key_error("case missing operations"))?;
    for op in ops {
        let key = op
            .get("key")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::key_error("operation missing key"))?;
        let out_sha = op
            .get("outputSha256")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::key_error("operation missing outputSha256"))?;
        let expected_dir = Path::new(&expected_root).join(key);
        if !expected_dir.join("result.json").is_file() {
            return Ok(Some(format!(
                "expected output absent ({})",
                expected_dir.display()
            )));
        }
        let (stored, _) = tree_digest(&expected_dir)?;
        if stored != out_sha {
            return Ok(Some(format!(
                "expected {key} sha256 {stored} != manifest {out_sha}"
            )));
        }
    }
    Ok(None)
}

fn select_cases(manifest: &Value, only: &[String]) -> RpcResult<Vec<Value>> {
    let cases = manifest
        .get("cases")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::key_error("manifest missing cases"))?;
    if only.is_empty() {
        return Ok(cases.clone());
    }
    let mut selected = Vec::new();
    for case in cases {
        let id = case
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::key_error("case missing id"))?;
        if only.iter().any(|pat| fnmatchcase(id, pat)) {
            selected.push(case.clone());
        }
    }
    Ok(selected)
}

fn validate_manifest(
    manifest: &Value,
    tolerances: &Value,
    known_operations: &HashSet<&str>,
    manifest_schema: &str,
) -> RpcResult<Vec<String>> {
    let mut problems = Vec::new();
    if manifest.get("schema").and_then(Value::as_str) != Some(manifest_schema) {
        problems.push(format!("manifest schema must be {manifest_schema}"));
    }
    let cases = manifest
        .get("cases")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::key_error("manifest missing cases"))?;
    let tol_ops = tolerances
        .get("operations")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::key_error("tolerances missing operations"))?;

    let mut seen: HashSet<&str> = HashSet::new();
    for case in cases {
        let id = case
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::key_error("case missing id"))?;
        if !seen.insert(id) {
            problems.push(format!("duplicate case {id}"));
        }
        let visibility = case.get("visibility").and_then(Value::as_str).unwrap_or("");
        if visibility != "public" && visibility != "private" {
            problems.push(format!("{id}: visibility must be public or private"));
        }
        let has_licence = case
            .get("origin")
            .and_then(Value::as_object)
            .and_then(|o| o.get("licence"))
            .is_some_and(|v| match v {
                Value::Null | Value::Bool(false) => false,
                Value::String(s) => !s.is_empty(),
                Value::Array(a) => !a.is_empty(),
                Value::Object(m) => !m.is_empty(),
                _ => true,
            });
        if visibility == "public" && !has_licence {
            problems.push(format!("{id}: a public case names its licence"));
        }
        let ops = case
            .get("operations")
            .and_then(Value::as_array)
            .ok_or_else(|| RpcError::key_error("case missing operations"))?;
        let mut op_keys: HashSet<&str> = HashSet::new();
        let mut dup_key = false;
        for op in ops {
            let key = op
                .get("key")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::key_error("operation missing key"))?;
            if !op_keys.insert(key) {
                dup_key = true;
            }
        }
        if dup_key {
            problems.push(format!("{id}: duplicate operation key"));
        }
        for op in ops {
            let op_name = op
                .get("op")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::key_error("operation missing op"))?;
            if !known_operations.contains(op_name) {
                problems.push(format!("{id}: unknown operation {op_name}"));
            }
            if !tol_ops.contains_key(op_name) {
                problems.push(format!("{id}: {op_name} has no tolerance entry"));
            }
        }
    }
    Ok(problems)
}

fn compare_font_signatures(exp_sig: &Value, act_sig: &Value, pointer: &str) -> Vec<String> {
    let mut diffs = Vec::new();
    for key in ["family", "subfamily"] {
        let exp_v = exp_sig.get(key).unwrap_or(&Value::Null);
        let act_v = act_sig.get(key).unwrap_or(&Value::Null);
        if exp_v != act_v {
            add_diff(
                &mut diffs,
                pointer,
                format!(
                    "font {key} {} != expected {}",
                    py_value_repr(act_v),
                    py_value_repr(exp_v)
                ),
            );
        }
    }
    let to_set = |sig: &Value| -> BTreeSet<i64> {
        sig.get("codepoints")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(Value::as_i64).collect())
            .unwrap_or_default()
    };
    let exp_cp = to_set(exp_sig);
    let act_cp = to_set(act_sig);
    if exp_cp != act_cp {
        let missing: Vec<i64> = exp_cp.difference(&act_cp).copied().collect();
        let extra: Vec<i64> = act_cp.difference(&exp_cp).copied().collect();
        let fmt_slice = |items: &[i64]| -> String {
            let head: Vec<String> = items.iter().take(8).map(ToString::to_string).collect();
            format!("[{}]", head.join(", "))
        };
        add_diff(
            &mut diffs,
            pointer,
            format!(
                "font cmap differs: missing {} {}, extra {} {}",
                missing.len(),
                fmt_slice(&missing),
                extra.len(),
                fmt_slice(&extra)
            ),
        );
    }
    diffs
}

fn diff_canonical_xml(exp_xml: &str, act_xml: &str, pointer: &str) -> Vec<String> {
    if exp_xml == act_xml {
        return Vec::new();
    }
    let exp_chars: Vec<char> = exp_xml.chars().collect();
    let act_chars: Vec<char> = act_xml.chars().collect();
    let at = exp_chars
        .iter()
        .zip(act_chars.iter())
        .position(|(a, b)| a != b)
        .unwrap_or_else(|| exp_chars.len().min(act_chars.len()));
    let start = at.saturating_sub(40);
    let exp_slice: String = exp_chars[start..(at + 60).min(exp_chars.len())]
        .iter()
        .collect();
    let act_slice: String = act_chars[start..(at + 60).min(act_chars.len())]
        .iter()
        .collect();
    let mut diffs = Vec::new();
    add_diff(
        &mut diffs,
        pointer,
        format!(
            "canonical XML differs at char {at}: expected {} got {}",
            py_str_repr(&exp_slice),
            py_str_repr(&act_slice)
        ),
    );
    diffs
}

fn freeze_op(out: &str, target: &str, input_path: &str, tolerance: &Value) -> RpcResult<Value> {
    let out_dir = Path::new(out);
    let raw = read_json_file(&out_dir.join("result.json"))?;
    let result = normalize_result(&raw, out, input_path, tolerance);
    let target_dir = Path::new(target);
    if target_dir.exists() {
        std::fs::remove_dir_all(target_dir).map_err(|e| map_io_err(target_dir, e))?;
    }
    std::fs::create_dir_all(target_dir).map_err(|e| map_io_err(target_dir, e))?;
    let mut blobs = Vec::new();
    collect_blobs(&result, &mut blobs);
    for blob in blobs {
        let src = out_dir.join(&blob);
        let dst = target_dir.join(&blob);
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent).map_err(|e| map_io_err(parent, e))?;
        }
        std::fs::copy(&src, &dst).map_err(|e| map_io_err(&src, e))?;
    }
    write_json_file(&target_dir.join("result.json"), &result)?;
    let (digest, size) = tree_digest(target_dir)?;
    Ok(json!({"outputSha256": digest, "outputBytes": size}))
}

fn compare_case_op(
    case: &Value,
    op: &Value,
    actual_dir: &str,
    private_root: &str,
    corpus: &str,
    tolerances: &Value,
) -> RpcResult<Value> {
    let (input_path, expected_root) = case_paths(case, private_root, corpus)?;
    let op_key = op
        .get("key")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::key_error("operation missing key"))?;
    let op_name = op
        .get("op")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::key_error("operation missing op"))?;
    let expected_dir = Path::new(&expected_root).join(op_key);
    let expected_dir_str = expected_dir.to_string_lossy().into_owned();
    let default_tol = json!({});
    let tolerance = tolerances
        .get("operations")
        .and_then(Value::as_object)
        .and_then(|m| m.get(op_name))
        .unwrap_or(&default_tol);
    let default_rules = json!({});
    let rules = tolerances.get("rules").unwrap_or(&default_rules);

    let expected = read_json_file(&expected_dir.join("result.json"))?;
    let raw_actual = read_json_file(&Path::new(actual_dir).join("result.json"))?;
    let actual = normalize_result(&raw_actual, actual_dir, &input_path, tolerance);
    let ctx = CompareCtx {
        expected_dir: &expected_dir_str,
        actual_dir,
        tolerance,
        rules,
    };
    let mut out = CompareOut {
        diffs: Vec::new(),
        ooxml_pairs: Vec::new(),
    };
    compare_value_rec(&expected, &actual, "", &ctx, &mut out)?;
    Ok(json!({
        "diffs": out.diffs,
        "ooxml_pairs": out.ooxml_pairs,
    }))
}

fn summarize_check(
    mut report: Value,
    work: &str,
    report_path: Option<&str>,
    require_private: bool,
) -> RpcResult<Value> {
    let mut failures: usize = 0;
    let mut unavailable: usize = 0;
    let mut ran: usize = 0;
    let mut total_cases: usize = 0;

    if let Some(cases) = report.get_mut("cases").and_then(Value::as_array_mut) {
        total_cases = cases.len();
        for case in cases.iter_mut() {
            let status = case.get("status").and_then(Value::as_str).unwrap_or("");
            if status == "unavailable" {
                unavailable += 1;
                let vis = case.get("visibility").and_then(Value::as_str).unwrap_or("");
                if vis == "public" || require_private {
                    failures += 1;
                }
                continue;
            }
            let ops = case
                .get("operations")
                .and_then(Value::as_array)
                .map_or(&[][..], Vec::as_slice);
            ran += ops.len();
            let mut all_ok = true;
            for op in ops {
                let op_status = op.get("status").and_then(Value::as_str).unwrap_or("");
                if op_status != "pass" && op_status != "produced" {
                    all_ok = false;
                }
                if op
                    .get("diffs")
                    .and_then(Value::as_array)
                    .is_some_and(|d| !d.is_empty())
                {
                    failures += 1;
                }
            }
            if let Some(obj) = case.as_object_mut() {
                obj.insert(
                    "status".to_string(),
                    Value::String(if all_ok { "pass" } else { "fail" }.to_string()),
                );
            }
        }
    }
    if let Some(path) = report_path {
        if !path.is_empty() {
            write_json_file(Path::new(path), &report)?;
        }
    }
    let summary = format!(
        "golden documents: {ran} operation(s) on {} case(s), {unavailable} case(s) unavailable, {failures} failure(s); outputs in {work}",
        total_cases.saturating_sub(unavailable)
    );
    Ok(json!({
        "summary": summary,
        "exit_code": if failures > 0 { 1 } else { 0 },
    }))
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "sha256_file" => {
            let path = payload
                .get("path")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::type_error("path must be a string"))?;
            Ok(Value::String(sha256_file(Path::new(path))?))
        }
        "tree_files" => {
            let root = payload
                .get("root")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::type_error("root must be a string"))?;
            let files = tree_files(Path::new(root))?;
            Ok(Value::Array(files.into_iter().map(Value::String).collect()))
        }
        "tree_digest" => {
            let path = payload
                .get("path")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::type_error("path must be a string"))?;
            let (digest, size) = tree_digest(Path::new(path))?;
            Ok(json!([digest, size]))
        }
        "canonical_json" => {
            let value = payload.get("value").unwrap_or(&Value::Null);
            Ok(Value::String(canonical_json(value)?))
        }
        "normalize_strings" => {
            let value = payload.get("value").unwrap_or(&Value::Null);
            let replacements: Vec<(String, String)> = payload
                .get("replacements")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|pair| {
                            let items = pair.as_array()?;
                            if items.len() == 2 {
                                Some((
                                    items[0].as_str()?.to_string(),
                                    items[1].as_str()?.to_string(),
                                ))
                            } else {
                                None
                            }
                        })
                        .collect()
                })
                .unwrap_or_default();
            let font_urls = payload
                .get("font_urls")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Ok(normalize_strings(value, &replacements, font_urls))
        }
        "drop_pointer" => {
            let value = payload.get("value").unwrap_or(&Value::Null);
            let parts_owned: Vec<String> = payload
                .get("parts")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            let parts: Vec<&str> = parts_owned.iter().map(String::as_str).collect();
            Ok(drop_pointer(value, &parts))
        }
        "normalize_result" => {
            let result = payload.get("result").unwrap_or(&Value::Null);
            let out = payload.get("out").and_then(Value::as_str).unwrap_or("");
            let input_path = payload
                .get("input_path")
                .and_then(Value::as_str)
                .unwrap_or("");
            let default_tol = json!({});
            let tolerance = payload.get("tolerance").unwrap_or(&default_tol);
            Ok(normalize_result(result, out, input_path, tolerance))
        }
        "blobs" => {
            let value = payload.get("value").unwrap_or(&Value::Null);
            let mut found = Vec::new();
            collect_blobs(value, &mut found);
            Ok(Value::Array(found.into_iter().map(Value::String).collect()))
        }
        "validate_manifest" => {
            let manifest = payload
                .get("manifest")
                .ok_or_else(|| RpcError::value_error("missing manifest"))?;
            let tolerances = payload
                .get("tolerances")
                .ok_or_else(|| RpcError::value_error("missing tolerances"))?;
            let known_owned: Vec<String> = payload
                .get("known_operations")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            let known: HashSet<&str> = known_owned.iter().map(String::as_str).collect();
            let schema = payload
                .get("manifest_schema")
                .and_then(Value::as_str)
                .unwrap_or("tofu.golden-documents/v1");
            let problems = validate_manifest(manifest, tolerances, &known, schema)?;
            Ok(Value::Array(
                problems.into_iter().map(Value::String).collect(),
            ))
        }
        "select_cases" => {
            let manifest = payload
                .get("manifest")
                .ok_or_else(|| RpcError::value_error("missing manifest"))?;
            let only: Vec<String> = payload
                .get("only")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            Ok(Value::Array(select_cases(manifest, &only)?))
        }
        "case_paths" => {
            let case = payload
                .get("case")
                .ok_or_else(|| RpcError::value_error("missing case"))?;
            let private_root = payload
                .get("private_root")
                .and_then(Value::as_str)
                .unwrap_or("");
            let corpus = payload
                .get("corpus")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::value_error("missing corpus"))?;
            let (inp, exp) = case_paths(case, private_root, corpus)?;
            Ok(json!([inp, exp]))
        }
        "availability" => {
            let case = payload
                .get("case")
                .ok_or_else(|| RpcError::value_error("missing case"))?;
            let private_root = payload
                .get("private_root")
                .and_then(Value::as_str)
                .unwrap_or("");
            let corpus = payload
                .get("corpus")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::value_error("missing corpus"))?;
            Ok(match availability(case, private_root, corpus)? {
                Some(reason) => Value::String(reason),
                None => Value::Null,
            })
        }
        "compare_raster" => {
            let exp_path = payload
                .get("exp_path")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::type_error("exp_path must be a string"))?;
            let act_path = payload
                .get("act_path")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::type_error("act_path must be a string"))?;
            let rule = payload
                .get("rule")
                .ok_or_else(|| RpcError::value_error("missing rule"))?;
            let pointer = payload.get("pointer").and_then(Value::as_str).unwrap_or("");
            let mut diffs = Vec::new();
            compare_raster(
                Path::new(exp_path),
                Path::new(act_path),
                rule,
                pointer,
                &mut diffs,
            )?;
            Ok(json!({"diffs": diffs}))
        }
        "compare_value" => {
            let exp = payload.get("exp").unwrap_or(&Value::Null);
            let act = payload.get("act").unwrap_or(&Value::Null);
            let pointer = payload.get("pointer").and_then(Value::as_str).unwrap_or("");
            let default_ctx = json!({});
            let ctx_val = payload.get("ctx").unwrap_or(&default_ctx);
            let default_tol = json!({});
            let default_rules = json!({});
            let ctx = CompareCtx {
                expected_dir: ctx_val
                    .get("expected_dir")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                actual_dir: ctx_val
                    .get("actual_dir")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                tolerance: ctx_val.get("tolerance").unwrap_or(&default_tol),
                rules: ctx_val.get("rules").unwrap_or(&default_rules),
            };
            let mut out = CompareOut {
                diffs: Vec::new(),
                ooxml_pairs: Vec::new(),
            };
            compare_value_rec(exp, act, pointer, &ctx, &mut out)?;
            Ok(json!({
                "diffs": out.diffs,
                "ooxml_pairs": out.ooxml_pairs,
            }))
        }
        "write_json" => {
            let path = payload
                .get("path")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::type_error("path must be a string"))?;
            let value = payload.get("value").unwrap_or(&Value::Null);
            write_json_file(Path::new(path), value)?;
            Ok(Value::Null)
        }
        "compare_font_signatures" => {
            let exp_sig = payload
                .get("exp_sig")
                .ok_or_else(|| RpcError::value_error("missing exp_sig"))?;
            let act_sig = payload
                .get("act_sig")
                .ok_or_else(|| RpcError::value_error("missing act_sig"))?;
            let pointer = payload.get("pointer").and_then(Value::as_str).unwrap_or("");
            Ok(json!({"diffs": compare_font_signatures(exp_sig, act_sig, pointer)}))
        }
        "diff_canonical_xml" => {
            let exp_xml = payload
                .get("exp_xml")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::type_error("exp_xml must be a string"))?;
            let act_xml = payload
                .get("act_xml")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::type_error("act_xml must be a string"))?;
            let pointer = payload.get("pointer").and_then(Value::as_str).unwrap_or("");
            Ok(json!({"diffs": diff_canonical_xml(exp_xml, act_xml, pointer)}))
        }
        "freeze_op" => {
            let out = payload
                .get("out")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::type_error("out must be a string"))?;
            let target = payload
                .get("target")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::type_error("target must be a string"))?;
            let input_path = payload
                .get("input_path")
                .and_then(Value::as_str)
                .unwrap_or("");
            let default_tol = json!({});
            let tolerance = payload.get("tolerance").unwrap_or(&default_tol);
            freeze_op(out, target, input_path, tolerance)
        }
        "compare_case_op" => {
            let case = payload
                .get("case")
                .ok_or_else(|| RpcError::value_error("missing case"))?;
            let op_obj = payload
                .get("op")
                .ok_or_else(|| RpcError::value_error("missing op"))?;
            let actual_dir = payload
                .get("actual_dir")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::type_error("actual_dir must be a string"))?;
            let private_root = payload
                .get("private_root")
                .and_then(Value::as_str)
                .unwrap_or("");
            let corpus = payload
                .get("corpus")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::value_error("missing corpus"))?;
            let tolerances = payload
                .get("tolerances")
                .ok_or_else(|| RpcError::value_error("missing tolerances"))?;
            compare_case_op(case, op_obj, actual_dir, private_root, corpus, tolerances)
        }
        "summarize_check" => {
            let report = payload
                .get("report")
                .cloned()
                .ok_or_else(|| RpcError::value_error("missing report"))?;
            let work = payload.get("work").and_then(Value::as_str).unwrap_or("");
            let report_path = payload.get("report_path").and_then(Value::as_str);
            let require_private = payload
                .get("require_private")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            summarize_check(report, work, report_path, require_private)
        }
        _ => Err(RpcError::value_error(format!(
            "unknown scripts.golden_documents op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageBuffer, Rgb};

    fn default_rules() -> Value {
        json!({
            "number": {"abs": 1e-9},
            "raster": {
                "maxMeanAbsDiff": 2.0,
                "pixelThreshold": 48,
                "maxFractionOverThreshold": 0.01
            }
        })
    }

    #[test]
    fn fnmatchcase_matches_across_slashes_and_char_classes() {
        assert!(fnmatchcase("/pages/0/links/0/x", "/pages/*/links/*"));
        assert!(!fnmatchcase("/pages/0/width", "/pages/*/links/*"));
        assert!(fnmatchcase("a1", "a[0-9]"));
        assert!(!fnmatchcase("ab", "a[0-9]"));
        assert!(fnmatchcase("ab", "a[!0-9]"));
        assert!(fnmatchcase("a[b", "a[b"));
    }

    #[test]
    fn compare_value_strict_bool_vs_int_and_text_diff() {
        let exp = json!({"text": "a\nb", "n": 1.0, "items": [1, 2], "k": true});
        let act = json!({"text": "a b", "n": 1.001, "items": [1], "extra": 0, "k": 1});
        let res = dispatch(
            "compare_value",
            &json!({
                "exp": exp,
                "act": act,
                "pointer": "",
                "ctx": {"tolerance": {}, "rules": default_rules()}
            }),
        )
        .unwrap();
        let diffs: Vec<String> = res["diffs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        let joined = diffs.join("\n");
        for frag in [
            "/text: text differs",
            "/n: 1.001",
            "/items: array length",
            "/extra: unexpected",
            "/k: 1 != expected True",
        ] {
            assert!(joined.contains(frag), "missing {frag} in:\n{joined}");
        }

        // 0.1 + 0.2 tolerance
        let float_ok = dispatch(
            "compare_value",
            &json!({
                "exp": {"n": 0.3},
                "act": {"n": 0.1_f64 + 0.2_f64},
                "pointer": "",
                "ctx": {"tolerance": {}, "rules": default_rules()}
            }),
        )
        .unwrap();
        assert_eq!(float_ok["diffs"], json!([]));
    }

    #[test]
    fn operation_number_rule_widens_only_matching_path() {
        let tolerance = json!({"numbers": [{"path": "/pages/*/links/*", "abs": 0.002}]});
        let exp = json!({"pages": [{"links": [{"x": 0.5}], "width": 10}]});
        let ok = dispatch(
            "compare_value",
            &json!({
                "exp": exp,
                "act": {"pages": [{"links": [{"x": 0.501}], "width": 10}]},
                "pointer": "",
                "ctx": {"tolerance": tolerance, "rules": default_rules()}
            }),
        )
        .unwrap();
        assert_eq!(ok["diffs"], json!([]));

        let bad_width = dispatch(
            "compare_value",
            &json!({
                "exp": exp,
                "act": {"pages": [{"links": [{"x": 0.5}], "width": 10.001}]},
                "pointer": "",
                "ctx": {"tolerance": tolerance, "rules": default_rules()}
            }),
        )
        .unwrap();
        assert!(!bad_width["diffs"].as_array().unwrap().is_empty());
    }

    #[test]
    fn raster_comparison_handles_noise_shift_and_size() {
        let base =
            std::env::temp_dir().join(format!("tofu-golden-raster-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        let make_png = |name: &str, w: u32, h: u32, pixels: &[((u32, u32), [u8; 3])]| {
            let mut img = ImageBuffer::from_pixel(w, h, Rgb([255u8, 255, 255]));
            for &((x, y), rgb) in pixels {
                img.put_pixel(x, y, Rgb(rgb));
            }
            let p = base.join(name);
            img.save(&p).unwrap();
            p
        };

        let mut block = Vec::new();
        for x in 10..30 {
            for y in 10..30 {
                block.push(((x, y), [0, 0, 0]));
            }
        }
        let exp_p = make_png("exp.png", 100, 100, &block);

        let noisy: Vec<_> = block
            .iter()
            .map(|&((x, y), c)| ((x, y), if x == 10 { [40, 40, 40] } else { c }))
            .collect();
        let noisy_p = make_png("noisy.png", 100, 100, &noisy);

        let mut diffs = Vec::new();
        compare_raster(&exp_p, &noisy_p, &default_rules()["raster"], "", &mut diffs).unwrap();
        assert!(diffs.is_empty(), "unexpected diffs: {diffs:?}");

        let moved: Vec<_> = block.iter().map(|&((x, y), c)| ((x + 40, y), c)).collect();
        let moved_p = make_png("moved.png", 100, 100, &moved);
        compare_raster(&exp_p, &moved_p, &default_rules()["raster"], "", &mut diffs).unwrap();
        assert!(diffs.iter().any(|d| d.contains("raster mean")));

        diffs.clear();
        let wrong_size_p = make_png("size.png", 100, 101, &[]);
        compare_raster(
            &exp_p,
            &wrong_size_p,
            &default_rules()["raster"],
            "",
            &mut diffs,
        )
        .unwrap();
        assert!(diffs.iter().any(|d| d.contains("raster size")));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn canonical_json_sorts_keys_with_one_space_indent() {
        let s = canonical_json(&json!({"b": [2, 1], "a": {"z": 1, "m": true}})).unwrap();
        assert_eq!(
            s,
            "{\n \"a\": {\n  \"m\": true,\n  \"z\": 1\n },\n \"b\": [\n  2,\n  1\n ]\n}\n"
        );
    }

    #[test]
    fn normalize_result_replaces_roots_font_urls_and_ignores_globs() {
        let out = "/tmp/nonexistent-golden-out";
        let res = json!({
            "html": format!("<img src='file://{out}/a.png'> src: url('file:///home/x/w400.woff2')"),
            "a": [{"sizeKB": 3, "page": 1}]
        });
        let norm = normalize_result(
            &res,
            out,
            "/tmp/in.pptx",
            &json!({"normalize": ["font-face-url"], "ignore": ["/a/*/sizeKB"]}),
        );
        assert_eq!(
            norm["html"],
            "<img src='file://{out}/a.png'> src: url('{font-file}')"
        );
        assert_eq!(norm["a"], json!([{"page": 1}]));
    }

    #[test]
    fn font_xml_manifest_and_summary_helpers() {
        let fdiffs = compare_font_signatures(
            &json!({"family": "Inter", "subfamily": "Regular", "codepoints": [65, 66]}),
            &json!({"family": "Arial", "subfamily": "Regular", "codepoints": [65, 67]}),
            "/pkg!/f.fntdata",
        );
        assert!(fdiffs
            .iter()
            .any(|d| d.contains("font family 'Arial' != expected 'Inter'")));
        assert!(fdiffs
            .iter()
            .any(|d| d.contains("font cmap differs: missing 1 [66], extra 1 [67]")));

        let xdiffs = diff_canonical_xml("<s><t>Hi</t></s>", "<s><t>Ho</t></s>", "/p!/s.xml");
        assert_eq!(xdiffs.len(), 1);
        assert!(xdiffs[0].contains("canonical XML differs at char 7"));

        let known: HashSet<&str> = HashSet::from(["doc.extract"]);
        let probs = validate_manifest(
            &json!({
                "schema": "wrong",
                "cases": [{"id": "c1", "visibility": "public", "operations": [{"key": "k", "op": "nope"}]}]
            }),
            &json!({"operations": {}}),
            &known,
            "tofu.golden-documents/v1",
        )
        .unwrap();
        assert!(probs.iter().any(|p| p.contains("manifest schema must be")));
        assert!(probs.iter().any(|p| p.contains("names its licence")));
        assert!(probs.iter().any(|p| p.contains("unknown operation nope")));
        assert!(probs.iter().any(|p| p.contains("has no tolerance entry")));

        let sum = summarize_check(
            json!({
                "implementation": "python",
                "cases": [
                    {"id": "c1", "visibility": "public", "operations": [{"key": "k", "status": "pass", "diffs": []}]},
                    {"id": "c2", "visibility": "private", "status": "unavailable", "operations": []}
                ]
            }),
            "/tmp/w",
            None,
            false,
        )
        .unwrap();
        assert_eq!(sum["exit_code"], 0);
        assert!(sum["summary"]
            .as_str()
            .unwrap()
            .contains("1 operation(s) on 1 case(s), 1 case(s) unavailable, 0 failure(s)"));
    }
}
