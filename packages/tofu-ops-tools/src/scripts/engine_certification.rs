#![forbid(unsafe_code)]
//! Pure-Rust engine certification gate verdicts, JUnit XML parser/validator & path mapper,
//! Cargo failure log parser, authority hard-link snapshotting, atomic record publishing,
//! and companion crate source fingerprinting / executable staging.

use crate::error::{RpcError, RpcResult};
use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use walkdir::WalkDir;

#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};

fn is_truthy(val: &Value) -> bool {
    match val {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_i64().map_or_else(
            || {
                n.as_u64()
                    .map_or_else(|| n.as_f64().is_some_and(|f| f != 0.0), |u| u != 0)
            },
            |i| i != 0,
        ),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

fn sha256_file(path: &Path) -> RpcResult<String> {
    let mut file = fs::File::open(path).map_err(io_to_rpc)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = file.read(&mut buf).map_err(io_to_rpc)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

fn io_to_rpc(err: std::io::Error) -> RpcError {
    if err.kind() == std::io::ErrorKind::NotFound {
        RpcError::file_not_found(err.to_string())
    } else if err.kind() == std::io::ErrorKind::PermissionDenied {
        RpcError::permission_error(err.to_string())
    } else {
        RpcError::os_error(err.to_string())
    }
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn set_mode(path: &Path, mode: u32) -> RpcResult<()> {
    #[cfg(unix)]
    {
        let perms = fs::Permissions::from_mode(mode);
        fs::set_permissions(path, perms).map_err(io_to_rpc)?;
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
    }
    Ok(())
}

fn rel_posix(path: &Path) -> String {
    path.components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn sort_json_value(val: &Value) -> Value {
    match val {
        Value::Object(map) => {
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by(|a, b| a.0.cmp(b.0));
            let mut out = Map::new();
            for (k, v) in entries {
                out.insert(k.clone(), sort_json_value(v));
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(sort_json_value).collect()),
        other => other.clone(),
    }
}

fn format_pretty_sorted_json(val: &Value, indent: usize) -> RpcResult<String> {
    let sorted = sort_json_value(val);
    let indent_bytes = " ".repeat(indent);
    let formatter = serde_json::ser::PrettyFormatter::with_indent(indent_bytes.as_bytes());
    let mut buf = Vec::new();
    let mut ser = serde_json::Serializer::with_formatter(&mut buf, formatter);
    serde::Serialize::serialize(&sorted, &mut ser)
        .map_err(|e| RpcError::value_error(format!("json serialize error: {e}")))?;
    String::from_utf8(buf).map_err(|e| RpcError::value_error(e.to_string()))
}

// ── Authority hard-link snapshot ──

pub fn snapshot_authority(source: &Path, target: &Path) -> RpcResult<()> {
    if fs::symlink_metadata(target).is_ok() {
        fs::remove_dir_all(target).map_err(io_to_rpc)?;
    }
    fs::create_dir_all(target).map_err(io_to_rpc)?;

    for dir_name in ["payload-segments", "blocks"] {
        let src_dir = source.join(dir_name);
        if src_dir.is_dir() {
            for entry_res in WalkDir::new(&src_dir) {
                let entry = entry_res.map_err(|e| RpcError::os_error(e.to_string()))?;
                let rel = entry
                    .path()
                    .strip_prefix(&src_dir)
                    .map_err(|e| RpcError::os_error(e.to_string()))?;
                let dst = target.join(dir_name).join(rel);
                if entry.file_type().is_dir() {
                    fs::create_dir_all(&dst).map_err(io_to_rpc)?;
                } else {
                    if let Some(parent) = dst.parent() {
                        fs::create_dir_all(parent).map_err(io_to_rpc)?;
                    }
                    fs::hard_link(entry.path(), &dst).map_err(io_to_rpc)?;
                }
            }
        }
    }

    for name in [
        "CONTROL",
        "LOCK",
        "payload-read-hints.cache",
        "store-format.v1",
    ] {
        let src = source.join(name);
        if src.exists() {
            fs::copy(&src, target.join(name)).map_err(io_to_rpc)?;
        }
    }

    let entries = fs::read_dir(source).map_err(io_to_rpc)?;
    for entry_res in entries {
        let entry = entry_res.map_err(io_to_rpc)?;
        let fname = entry.file_name();
        if fname.to_string_lossy().ends_with(".wal") {
            fs::copy(entry.path(), target.join(&fname)).map_err(io_to_rpc)?;
        }
    }
    Ok(())
}

// ── Clean stop, drill verdict, offline verify parser ──

pub fn clean_stop_verdict(
    log_text: &str,
    wal_sizes: &Map<String, Value>,
    seed_present: bool,
) -> Value {
    let stop_timed_out = log_text.contains("child_exit state=timeout");
    let final_checkpoint_done = log_text.lines().any(|line| {
        line.contains("\"target\":\"shutdown_timing\"")
            && line.contains("step=authority_checkpoint state=done")
    });
    let any_wal_nonzero = wal_sizes.values().any(is_truthy);
    let ok = !stop_timed_out && final_checkpoint_done && !any_wal_nonzero && seed_present;
    let summary = json!({
        "stop_timed_out": stop_timed_out,
        "final_checkpoint_done": final_checkpoint_done,
        "wal_bytes": Value::Object(wal_sizes.clone()),
        "seed_present": seed_present,
    });
    json!([ok, summary])
}

pub fn expected_rows(source: &str) -> (Vec<String>, i64) {
    if source == "crash" {
        ((1..4).map(|idx| format!("2099-12-{idx:02}")).collect(), 0)
    } else if source.starts_with("killstop") {
        (Vec::new(), 30)
    } else {
        (Vec::new(), 0)
    }
}

fn val_py_str(val: Option<&Value>) -> String {
    match val {
        None | Some(Value::Null) => "None".to_owned(),
        Some(Value::Bool(true)) => "True".to_owned(),
        Some(Value::Bool(false)) => "False".to_owned(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(other) => other.to_string(),
    }
}

pub fn drill_verdict(probes: &Map<String, Value>, legs_list: &[Value]) -> Value {
    let empty = Map::new();
    let mut problems: Vec<String> = Vec::new();

    for (name, result_val) in probes {
        let result = result_val.as_object().unwrap_or(&empty);
        let rc = result.get("rc");
        if rc.and_then(Value::as_i64) != Some(0) {
            problems.push(format!("probe {name} exited {}", val_py_str(rc)));
        } else if name == "crash" {
            let commits: Vec<Option<&str>> = result
                .get("commits")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .map(|c| c.get("label").and_then(Value::as_str))
                        .collect()
                })
                .unwrap_or_default();
            let expected_labels = vec![
                Some("before-first-table"),
                Some("during-build-1"),
                Some("during-build-2"),
            ];
            if result.get("built_before_kill") != Some(&Value::Bool(false))
                || commits != expected_labels
            {
                problems.push(
                    "crash probe did not kill inside the packed-filter build after its 3 commits"
                        .to_owned(),
                );
            }
        } else {
            let commits_len = result
                .get("commits")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            let last_step = result
                .get("last_step")
                .filter(|v| !v.is_null())
                .map(|v| val_py_str(Some(v)))
                .unwrap_or_default();
            if result.get("kill_step_never_reached").is_some_and(is_truthy)
                || commits_len != 30
                || !last_step.starts_with("step=authority_checkpoint state=start")
            {
                problems.push(format!(
                    "probe {name} did not kill at step=authority_checkpoint after 30 commits"
                ));
            }
        }
    }

    let mut legs: Vec<(String, String, &Map<String, Value>)> = Vec::with_capacity(legs_list.len());
    for entry in legs_list {
        if let Some(arr) = entry.as_array() {
            if arr.len() == 3 {
                let source = arr[0].as_str().unwrap_or_default().to_owned();
                let engine = arr[1].as_str().unwrap_or_default().to_owned();
                let leg = arr[2].as_object().unwrap_or(&empty);
                legs.push((source, engine, leg));
            }
        }
    }
    legs.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));

    let mut digests: HashSet<Option<String>> = HashSet::new();
    for (source, engine, leg) in &legs {
        let label = format!("{source}/{engine}");
        let serve = leg
            .get("serve")
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        let verify = leg
            .get("verify")
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        let (december, november) = expected_rows(source);

        if serve.get("serve_error").is_some_and(is_truthy)
            || serve.get("exit").and_then(Value::as_i64) != Some(0)
            || leg.get("serve_rc").and_then(Value::as_i64) != Some(0)
        {
            let detail = serve
                .get("serve_error")
                .filter(|v| is_truthy(v))
                .or_else(|| serve.get("exit"));
            problems.push(format!("{label}: serve failed ({})", val_py_str(detail)));
        }
        if serve.get("refusal_count").and_then(Value::as_i64) != Some(0)
            || !serve.get("write").is_some_and(is_truthy)
        {
            let saved = if serve.get("write").is_some_and(is_truthy) {
                "True"
            } else {
                "False"
            };
            problems.push(format!(
                "{label}: {} refused reads, write saved: {saved}",
                val_py_str(serve.get("refusal_count"))
            ));
        }
        let dec_val = Value::Array(december.into_iter().map(Value::String).collect());
        if serve.get("december_2099") != Some(&dec_val)
            || serve.get("november_2099_rows").and_then(Value::as_i64) != Some(november)
        {
            problems.push(format!(
                "{label}: acknowledged writes differ (December {}, November rows {})",
                val_py_str(serve.get("december_2099")),
                val_py_str(serve.get("november_2099_rows"))
            ));
        }
        if verify.get("rc").and_then(Value::as_i64) != Some(0)
            || verify.get("verdict").and_then(Value::as_str) != Some("ok")
            || verify.get("missing_blocks").and_then(Value::as_i64) != Some(0)
        {
            problems.push(format!(
                "{label}: offline verify rc={} verdict={} missing_blocks={}",
                val_py_str(verify.get("rc")),
                val_py_str(verify.get("verdict")),
                val_py_str(verify.get("missing_blocks"))
            ));
        }
        let digest = serve
            .get("sha256")
            .filter(|v| !v.is_null())
            .map(|v| val_py_str(Some(v)));
        digests.insert(digest);
    }

    let mut digest_strs: Vec<String> = digests
        .iter()
        .map(|d| d.clone().unwrap_or_else(|| "None".to_owned()))
        .collect();
    digest_strs.sort();
    if digests.len() != 1 || digests.contains(&None) {
        let formatted = format!(
            "[{}]",
            digest_strs
                .iter()
                .map(|s| format!("'{s}'"))
                .collect::<Vec<_>>()
                .join(", ")
        );
        problems.push(format!(
            "legs disagree on the conversation digest: {formatted}"
        ));
    }

    let ok = problems.is_empty();
    json!([
        ok,
        {
            "problems": problems,
            "legs": legs.len(),
            "sha256": digest_strs,
        }
    ])
}

pub fn parse_verify(text: &str) -> Value {
    let mut fields: BTreeMap<&str, &str> = BTreeMap::new();
    for token in text.split_whitespace() {
        if let Some((key, value)) = token.split_once('=') {
            fields.entry(key).or_insert(value);
        }
    }
    let verdict = fields.get("verdict").copied().map(Value::from);
    let missing_blocks = fields
        .get("missing_blocks")
        .copied()
        .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|s| s.parse::<i64>().ok())
        .map(Value::from);
    json!({
        "verdict": verdict.unwrap_or(Value::Null),
        "missing_blocks": missing_blocks.unwrap_or(Value::Null),
    })
}

// ── Pure-Rust XML 1.0 parser for JUnit XML reports ──

#[derive(Debug, Clone)]
struct XmlNode {
    tag: String,
    attrs: BTreeMap<String, String>,
    children: Vec<XmlNode>,
}

impl XmlNode {
    fn attr(&self, name: &str) -> Option<&str> {
        self.attrs.get(name).map(String::as_str)
    }

    fn has_direct_child(&self, tag: &str) -> bool {
        self.children.iter().any(|c| c.tag == tag)
    }

    fn count_direct_children_in(&self, tags: &[&str]) -> usize {
        self.children
            .iter()
            .filter(|c| tags.contains(&c.tag.as_str()))
            .count()
    }

    fn iter_descendants_including_self<'a>(&'a self, out: &mut Vec<&'a XmlNode>) {
        out.push(self);
        for child in &self.children {
            child.iter_descendants_including_self(out);
        }
    }

    fn count_tag(&self, tag: &str) -> usize {
        let mut n = usize::from(self.tag == tag);
        for child in &self.children {
            n += child.count_tag(tag);
        }
        n
    }
}

struct XmlParser<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> XmlParser<'a> {
    fn new(input: &'a str) -> Self {
        let src = input.strip_prefix('\u{FEFF}').unwrap_or(input);
        Self {
            src,
            bytes: src.as_bytes(),
            pos: 0,
        }
    }

    fn rest(&self) -> &'a str {
        &self.src[self.pos..]
    }

    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len()
            && matches!(self.bytes[self.pos], b' ' | b'\t' | b'\n' | b'\r')
        {
            self.pos += 1;
        }
    }

    fn skip_misc(&mut self) -> RpcResult<()> {
        loop {
            self.skip_ws();
            if self.rest().starts_with("<!--") {
                let rest = &self.rest()[4..];
                let end = rest
                    .find("-->")
                    .ok_or_else(|| RpcError::value_error("unclosed XML comment"))?;
                self.pos += 4 + end + 3;
            } else if self.rest().starts_with("<?") {
                let rest = &self.rest()[2..];
                let end = rest
                    .find("?>")
                    .ok_or_else(|| RpcError::value_error("unclosed XML processing instruction"))?;
                self.pos += 2 + end + 2;
            } else if self.rest().starts_with("<!DOCTYPE") {
                self.pos += 9;
                let mut bracket_depth: usize = 0;
                let mut in_quote: Option<u8> = None;
                let mut closed = false;
                while self.pos < self.bytes.len() {
                    let b = self.bytes[self.pos];
                    self.pos += 1;
                    if let Some(q) = in_quote {
                        if b == q {
                            in_quote = None;
                        }
                    } else {
                        match b {
                            b'"' | b'\'' => in_quote = Some(b),
                            b'[' => bracket_depth += 1,
                            b']' => bracket_depth = bracket_depth.saturating_sub(1),
                            b'>' if bracket_depth == 0 => {
                                closed = true;
                                break;
                            }
                            _ => {}
                        }
                    }
                }
                if !closed {
                    return Err(RpcError::value_error("unclosed XML DOCTYPE"));
                }
            } else {
                break;
            }
        }
        Ok(())
    }

    fn parse_name(&mut self) -> RpcResult<String> {
        let start = self.pos;
        let mut iter = self.rest().char_indices();
        let Some((_, first)) = iter.next() else {
            return Err(RpcError::value_error("expected XML name"));
        };
        if !(first.is_alphabetic() || matches!(first, '_' | ':')) {
            return Err(RpcError::value_error("invalid XML name start"));
        }
        let mut end = first.len_utf8();
        for (idx, ch) in iter {
            if ch.is_alphanumeric() || matches!(ch, '_' | '-' | '.' | ':') {
                end = idx + ch.len_utf8();
            } else {
                break;
            }
        }
        self.pos = start + end;
        Ok(self.src[start..self.pos].to_owned())
    }

    fn unescape_entities(raw: &str) -> RpcResult<String> {
        if !raw.contains('&') {
            return Ok(raw.to_owned());
        }
        let mut out = String::with_capacity(raw.len());
        let mut rest = raw;
        while let Some(amp) = rest.find('&') {
            out.push_str(&rest[..amp]);
            rest = &rest[amp + 1..];
            let semi = rest
                .find(';')
                .ok_or_else(|| RpcError::value_error("unterminated XML entity reference"))?;
            let ent = &rest[..semi];
            rest = &rest[semi + 1..];
            match ent {
                "lt" => out.push('<'),
                "gt" => out.push('>'),
                "amp" => out.push('&'),
                "quot" => out.push('"'),
                "apos" => out.push('\''),
                _ if ent.starts_with("#x") || ent.starts_with("#X") => {
                    let cp = u32::from_str_radix(&ent[2..], 16)
                        .map_err(|_| RpcError::value_error("invalid hex character reference"))?;
                    let ch = char::from_u32(cp)
                        .ok_or_else(|| RpcError::value_error("invalid Unicode code point"))?;
                    out.push(ch);
                }
                _ if ent.starts_with('#') => {
                    let cp = ent[1..].parse::<u32>().map_err(|_| {
                        RpcError::value_error("invalid decimal character reference")
                    })?;
                    let ch = char::from_u32(cp)
                        .ok_or_else(|| RpcError::value_error("invalid Unicode code point"))?;
                    out.push(ch);
                }
                _ => {
                    return Err(RpcError::value_error(format!(
                        "unknown XML entity: &{ent};"
                    )));
                }
            }
        }
        out.push_str(rest);
        Ok(out)
    }

    fn parse_attr_value(&mut self) -> RpcResult<String> {
        let quote = self
            .bytes
            .get(self.pos)
            .copied()
            .filter(|&b| b == b'"' || b == b'\'')
            .ok_or_else(|| RpcError::value_error("expected quoted attribute value"))?;
        self.pos += 1;
        let start = self.pos;
        while self.pos < self.bytes.len() && self.bytes[self.pos] != quote {
            if self.bytes[self.pos] == b'<' {
                return Err(RpcError::value_error("'<' not allowed in attribute value"));
            }
            self.pos += 1;
        }
        if self.pos >= self.bytes.len() {
            return Err(RpcError::value_error("unterminated XML attribute value"));
        }
        let raw = &self.src[start..self.pos];
        self.pos += 1;
        Self::unescape_entities(raw)
    }

    fn parse_element(&mut self, depth: usize) -> RpcResult<XmlNode> {
        if depth > 256 {
            return Err(RpcError::value_error("XML nesting depth exceeded"));
        }
        if !self.rest().starts_with('<') {
            return Err(RpcError::value_error("expected '<'"));
        }
        self.pos += 1;
        let tag = self.parse_name()?;
        let mut attrs = BTreeMap::new();
        loop {
            self.skip_ws();
            if self.rest().starts_with("/>") {
                self.pos += 2;
                return Ok(XmlNode {
                    tag,
                    attrs,
                    children: Vec::new(),
                });
            }
            if self.rest().starts_with('>') {
                self.pos += 1;
                break;
            }
            let key = self.parse_name()?;
            self.skip_ws();
            if !self.rest().starts_with('=') {
                return Err(RpcError::value_error("expected '=' in XML attribute"));
            }
            self.pos += 1;
            self.skip_ws();
            let val = self.parse_attr_value()?;
            if attrs.insert(key, val).is_some() {
                return Err(RpcError::value_error("duplicate XML attribute"));
            }
        }

        let mut children = Vec::new();
        loop {
            if self.pos >= self.bytes.len() {
                return Err(RpcError::value_error(format!(
                    "unclosed XML element <{tag}>"
                )));
            }
            if self.rest().starts_with("</") {
                self.pos += 2;
                let close_tag = self.parse_name()?;
                self.skip_ws();
                if !self.rest().starts_with('>') {
                    return Err(RpcError::value_error("expected '>' in closing tag"));
                }
                self.pos += 1;
                if close_tag != tag {
                    return Err(RpcError::value_error(format!(
                        "mismatched closing tag </{close_tag}> for <{tag}>"
                    )));
                }
                return Ok(XmlNode {
                    tag,
                    attrs,
                    children,
                });
            }
            if self.rest().starts_with("<!--") {
                let rest = &self.rest()[4..];
                let end = rest
                    .find("-->")
                    .ok_or_else(|| RpcError::value_error("unclosed XML comment"))?;
                self.pos += 4 + end + 3;
            } else if self.rest().starts_with("<![CDATA[") {
                let rest = &self.rest()[9..];
                let end = rest
                    .find("]]>")
                    .ok_or_else(|| RpcError::value_error("unclosed XML CDATA section"))?;
                self.pos += 9 + end + 3;
            } else if self.rest().starts_with("<?") {
                let rest = &self.rest()[2..];
                let end = rest
                    .find("?>")
                    .ok_or_else(|| RpcError::value_error("unclosed XML processing instruction"))?;
                self.pos += 2 + end + 2;
            } else if self.rest().starts_with('<') {
                children.push(self.parse_element(depth + 1)?);
            } else {
                // Consume text up to next '<' and validate entities.
                let next_lt = self
                    .rest()
                    .find('<')
                    .ok_or_else(|| RpcError::value_error("unexpected EOF inside XML element"))?;
                let text = &self.src[self.pos..self.pos + next_lt];
                if text.contains("]]>") {
                    return Err(RpcError::value_error("']]>' not allowed in XML text"));
                }
                Self::unescape_entities(text)?;
                self.pos += next_lt;
            }
        }
    }

    fn parse_document(&mut self) -> RpcResult<XmlNode> {
        self.skip_misc()?;
        if !self.rest().starts_with('<') {
            return Err(RpcError::value_error("empty or invalid XML document"));
        }
        let root = self.parse_element(0)?;
        self.skip_misc()?;
        if self.pos != self.bytes.len() {
            return Err(RpcError::value_error("trailing content after XML root"));
        }
        Ok(root)
    }
}

fn parse_junit_file(path: &Path) -> RpcResult<XmlNode> {
    let text = fs::read_to_string(path).map_err(io_to_rpc)?;
    let mut parser = XmlParser::new(&text);
    parser.parse_document()
}

// ── JUnit path/symlink mapper & recovery validator ──

fn junit_file_candidates(
    checkout: &Path,
    identity: &str,
    collection: bool,
) -> RpcResult<Vec<PathBuf>> {
    if identity.is_empty() {
        return Ok(Vec::new());
    }
    let parts: Vec<&str> = identity.split('.').collect();
    if parts
        .iter()
        .any(|p| p.is_empty() || p.contains('/') || p.contains('\\'))
    {
        return Ok(Vec::new());
    }
    let mut pending: Vec<(PathBuf, usize)> = vec![(checkout.to_path_buf(), 0)];
    let mut candidates: Vec<PathBuf> = Vec::new();
    while let Some((directory, start)) = pending.pop() {
        for end in (start + 1)..=parts.len() {
            let name = parts[start..end].join(".");
            let file = directory.join(format!("{name}.py"));
            if (!collection || end == parts.len()) && file.is_file() {
                let resolved = fs::canonicalize(&file).map_err(io_to_rpc)?;
                if resolved != file {
                    return Err(RpcError::value_error("JUnit test file uses a symlink"));
                }
                candidates.push(file);
            }
            let child = directory.join(&name);
            if end < parts.len() && child.is_dir() {
                let resolved = fs::canonicalize(&child).map_err(io_to_rpc)?;
                if resolved != child {
                    return Err(RpcError::value_error("JUnit test directory uses a symlink"));
                }
                pending.push((child, end));
            }
        }
    }
    Ok(candidates)
}

fn check_testcases_inside_suites(node: &XmlNode, in_suite: bool) -> bool {
    let now_in_suite = in_suite || node.tag == "testsuite";
    if node.tag == "testcase" && !now_in_suite {
        return false;
    }
    node.children
        .iter()
        .all(|c| check_testcases_inside_suites(c, now_in_suite))
}

fn validate_selection(checkout: &Path, selection: &[String]) -> RpcResult<Vec<PathBuf>> {
    let mut out = Vec::with_capacity(selection.len());
    for item in selection {
        let p = Path::new(item);
        if p.is_absolute() {
            return Err(RpcError::value_error(
                "selected test path is not a lexical checkout path",
            ));
        }
        let mut cur = checkout.to_path_buf();
        for comp in p.components() {
            match comp {
                Component::Normal(seg) => {
                    cur.push(seg);
                    if let Ok(meta) = fs::symlink_metadata(&cur) {
                        if meta.file_type().is_symlink() {
                            return Err(RpcError::value_error(
                                "selected test path is not a lexical checkout path",
                            ));
                        }
                    }
                }
                Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err(RpcError::value_error(
                        "selected test path is not a lexical checkout path",
                    ));
                }
            }
        }
        if cur.exists() {
            let resolved = fs::canonicalize(&cur).map_err(io_to_rpc)?;
            if resolved != cur {
                return Err(RpcError::value_error(
                    "selected test path is not a lexical checkout path",
                ));
            }
        }
        out.push(cur);
    }
    Ok(out)
}

pub fn failed_test_files(
    junit: &Path,
    checkout_raw: &Path,
    selection: Option<&[String]>,
) -> RpcResult<Vec<String>> {
    let root = parse_junit_file(junit)?;
    let mut all_nodes = Vec::new();
    root.iter_descendants_including_self(&mut all_nodes);
    let suites: Vec<&XmlNode> = all_nodes
        .iter()
        .copied()
        .filter(|n| n.tag == "testsuite")
        .collect();
    if !matches!(root.tag.as_str(), "testsuite" | "testsuites") || suites.is_empty() {
        return Err(RpcError::value_error("not a pytest JUnit testsuite report"));
    }

    for suite in &suites {
        for (tag, attr_name) in [
            ("testcase", "tests"),
            ("failure", "failures"),
            ("error", "errors"),
            ("skipped", "skipped"),
        ] {
            let declared = suite.attr(attr_name).unwrap_or("");
            let valid = !declared.is_empty()
                && declared.bytes().all(|b| b.is_ascii_digit())
                && declared.parse::<usize>().ok() == Some(suite.count_tag(tag));
            if !valid {
                return Err(RpcError::value_error(format!(
                    "JUnit {attr_name} count does not match its outcomes"
                )));
            }
        }
    }

    if !check_testcases_inside_suites(&root, false) {
        return Err(RpcError::value_error(
            "JUnit contains a testcase outside a testsuite",
        ));
    }

    let cases: Vec<&XmlNode> = all_nodes
        .iter()
        .copied()
        .filter(|n| n.tag == "testcase")
        .collect();
    let total_outcomes = all_nodes
        .iter()
        .filter(|n| matches!(n.tag.as_str(), "failure" | "error"))
        .count();

    let checkout = fs::canonicalize(checkout_raw).map_err(io_to_rpc)?;
    let selected: Option<Vec<PathBuf>> = match selection {
        Some(sel) => Some(validate_selection(&checkout, sel)?),
        None => None,
    };

    let mut files: BTreeSet<String> = BTreeSet::new();
    let mut mapped: usize = 0;

    for case in cases {
        let case_outcomes = case.count_direct_children_in(&["failure", "error"]);
        if case_outcomes == 0 {
            continue;
        }
        let name = case.attr("name").unwrap_or("");
        if name.is_empty() {
            return Err(RpcError::value_error(
                "JUnit failure has no testcase identity",
            ));
        }
        let classname = case.attr("classname").unwrap_or("");
        let identity = if classname.is_empty() {
            name
        } else {
            classname
        };
        let candidates = junit_file_candidates(&checkout, identity, classname.is_empty())?;
        if candidates.len() != 1 {
            return Err(RpcError::value_error(
                "JUnit failure cannot be mapped to a selected test file unambiguously",
            ));
        }
        let candidate = &candidates[0];
        let relative = candidate
            .strip_prefix(&checkout)
            .map_err(|_| RpcError::value_error("JUnit failure outside checkout"))?;
        let without_suffix = relative.with_extension("");
        let dotted_part = without_suffix
            .components()
            .any(|c| c.as_os_str().to_string_lossy().contains('.'));
        let in_selection = match &selected {
            None => true,
            Some(sel) => sel.iter().any(|target| {
                candidate == target || (target.is_dir() && candidate.starts_with(target))
            }),
        };
        if dotted_part || !in_selection {
            return Err(RpcError::value_error(
                "JUnit failure cannot be mapped to a selected test file",
            ));
        }
        files.insert(rel_posix(relative));
        mapped += case_outcomes;
    }

    if mapped != total_outcomes {
        return Err(RpcError::value_error(
            "JUnit contains a failure outside a testcase",
        ));
    }
    Ok(files.into_iter().collect())
}

pub fn failing_testcases(junit: &Path) -> RpcResult<Vec<(String, String)>> {
    let root = parse_junit_file(junit)?;
    let mut all_nodes = Vec::new();
    root.iter_descendants_including_self(&mut all_nodes);
    let mut out: BTreeSet<(String, String)> = BTreeSet::new();
    for node in all_nodes {
        if node.tag == "testcase"
            && (node.has_direct_child("failure") || node.has_direct_child("error"))
        {
            out.insert((
                node.attr("classname").unwrap_or("").to_owned(),
                node.attr("name").unwrap_or("").to_owned(),
            ));
        }
    }
    Ok(out.into_iter().collect())
}

pub fn require_recovered_testcases(
    first: &Path,
    rerun: &Path,
    checkout_raw: &Path,
    selection: &[String],
) -> RpcResult<()> {
    if !failed_test_files(rerun, checkout_raw, Some(selection))?.is_empty() {
        return Err(RpcError::value_error("serial JUnit still reports failures"));
    }
    let initial = parse_junit_file(first)?;
    let retried = parse_junit_file(rerun)?;
    let mut init_nodes = Vec::new();
    initial.iter_descendants_including_self(&mut init_nodes);
    let mut retry_nodes = Vec::new();
    retried.iter_descendants_including_self(&mut retry_nodes);

    let passed: Vec<&XmlNode> = retry_nodes
        .into_iter()
        .filter(|n| {
            n.tag == "testcase"
                && !n.has_direct_child("failure")
                && !n.has_direct_child("error")
                && !n.has_direct_child("skipped")
        })
        .collect();

    let checkout = fs::canonicalize(checkout_raw).map_err(io_to_rpc)?;
    for case in init_nodes {
        if case.tag != "testcase"
            || (!case.has_direct_child("failure") && !case.has_direct_child("error"))
        {
            continue;
        }
        let classname = case.attr("classname").unwrap_or("");
        let name = case.attr("name").unwrap_or("");
        if !classname.is_empty() {
            let matches = passed
                .iter()
                .filter(|item| {
                    item.attr("classname").unwrap_or("") == classname
                        && item.attr("name").unwrap_or("") == name
                })
                .count();
            if matches != 1 {
                return Err(RpcError::value_error(
                    "serial JUnit did not pass an original failed testcase exactly once",
                ));
            }
        } else {
            let original = junit_file_candidates(&checkout, name, true)?;
            let mut recovered = false;
            for item in &passed {
                let item_cls = item.attr("classname").unwrap_or("");
                if junit_file_candidates(&checkout, item_cls, false)? == original {
                    recovered = true;
                    break;
                }
            }
            if original.len() != 1 || !recovered {
                return Err(RpcError::value_error(
                    "serial JUnit did not prove collection recovered for a failed file",
                ));
            }
        }
    }
    Ok(())
}

fn ff_native_evaluate_rerun(
    first_junit: &Path,
    rerun_junit: &Path,
    checkout: &Path,
    failed: &[String],
    rerun_rc: i64,
    serial_cases_out: &Path,
) -> RpcResult<Value> {
    let mut ok = rerun_rc == 0;
    let mut rerun_report_error: Option<String> = None;
    if ok {
        if let Err(err) = require_recovered_testcases(first_junit, rerun_junit, checkout, failed) {
            ok = false;
            rerun_report_error = Some(err.message.clone());
        }
    }
    let classification = if ok {
        "load/timing flake: passed serially; dynamic parameter identity not proven"
    } else {
        "failed serially or recovery unproven: original failure retained"
    };

    let (serial_cases, serial_testcases): (Vec<[String; 2]>, Vec<String>) =
        match parse_junit_file(rerun_junit) {
            Ok(root) => {
                let mut nodes = Vec::new();
                root.iter_descendants_including_self(&mut nodes);
                let mut pairs = Vec::new();
                let mut names = BTreeSet::new();
                for n in nodes {
                    if n.tag == "testcase" {
                        let cls = n.attr("classname").unwrap_or("").to_owned();
                        let nm = n.attr("name").unwrap_or("").to_owned();
                        names.insert(nm.clone());
                        pairs.push([cls, nm]);
                    }
                }
                (pairs, names.into_iter().collect())
            }
            Err(_) => (Vec::new(), Vec::new()),
        };

    let original_failing: Vec<Value> = failing_testcases(first_junit)?
        .into_iter()
        .map(|(cls, nm)| json!({"classname": cls, "name": nm}))
        .collect();

    let report_doc = json!({
        "original_failing": original_failing,
        "serial": serial_cases,
    });
    let serialized = format_pretty_sorted_json(&report_doc, 1)?;
    fs::write(serial_cases_out, serialized).map_err(io_to_rpc)?;

    Ok(json!({
        "ok": ok,
        "classification": classification,
        "rerun_report_error": rerun_report_error,
        "serial_testcases": serial_testcases,
        "original_failing_testcases": original_failing,
    }))
}

// ── Cargo failure log & serial rerun verdict parser ──

pub fn parse_cargo_failures(rc: i64, log_text: &str) -> Value {
    if rc != 101 {
        return json!({"eligible": false, "names": []});
    }
    let re = Regex::new(
        r"(?:^|\n)failures:\n((?:[ \t]+[A-Za-z0-9_:]+\n)+)\ntest result: FAILED\. \d+ passed; (\d+) failed;",
    )
    .expect("valid cargo failure regex");
    let matches: Vec<_> = re.captures_iter(log_text).collect();
    if matches.len() != 1 {
        return json!({"eligible": false, "names": []});
    }
    let names: Vec<String> = matches[0][1]
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    let declared: usize = matches[0][2].parse().unwrap_or(usize::MAX);
    let unique: HashSet<&str> = names.iter().map(String::as_str).collect();
    if names.len() != declared || unique.len() != names.len() {
        return json!({"eligible": false, "names": []});
    }
    json!({"eligible": true, "names": names})
}

pub fn cargo_rerun_passed(rc: i64, log_text: &str) -> bool {
    if rc != 0 {
        return false;
    }
    let re = Regex::new(r"test result: (ok|FAILED)\. (\d+) passed; (\d+) failed;")
        .expect("valid cargo rerun regex");
    let verdicts: Vec<(&str, &str, &str)> = re
        .captures_iter(log_text)
        .map(|c| {
            (
                c.get(1).map_or("", |m| m.as_str()),
                c.get(2).map_or("", |m| m.as_str()),
                c.get(3).map_or("", |m| m.as_str()),
            )
        })
        .collect();
    verdicts == vec![("ok", "1", "0")]
}

// ── Atomic publish_record staging/finalization & previous_engines dedup ──

#[allow(clippy::too_many_arguments)]
fn stage_publish_record(
    staging_root: &Path,
    final_parent_name: &str,
    final_name: &str,
    engine_dir: &Path,
    document: &Value,
    binary_name: &str,
    library_name: &str,
    record_file: &str,
) -> RpcResult<String> {
    let staging = staging_root.join(final_parent_name).join(final_name);
    fs::create_dir_all(&staging).map_err(io_to_rpc)?;

    let sha_name = format!("{binary_name}.sha256");
    for name in [binary_name, library_name, "build.json", sha_name.as_str()] {
        let src = engine_dir.join(name);
        if src.is_file() {
            fs::copy(&src, staging.join(name)).map_err(io_to_rpc)?;
        }
    }
    for name in [binary_name, library_name] {
        let staged = staging.join(name);
        if staged.is_file() {
            set_mode(&staged, 0o555)?;
        }
    }

    let binary_sha = sha256_file(&staging.join(binary_name))?;
    let lib_path = staging.join(library_name);
    let lib_sha = if lib_path.is_file() {
        Value::String(sha256_file(&lib_path)?)
    } else {
        Value::Null
    };

    let mut doc = document.as_object().cloned().unwrap_or_default();
    doc.insert("binary_sha256".to_owned(), Value::String(binary_sha));
    doc.insert("library_sha256".to_owned(), lib_sha);
    let serialized = format_pretty_sorted_json(&Value::Object(doc), 1)?;
    fs::write(staging.join(record_file), serialized).map_err(io_to_rpc)?;
    Ok(staging.to_string_lossy().into_owned())
}

fn finalize_publish_record(staging_root: &Path, staging: &Path, final_dir: &Path) -> RpcResult<()> {
    if let Some(parent) = final_dir.parent() {
        fs::create_dir_all(parent).map_err(io_to_rpc)?;
    }
    fs::rename(staging, final_dir).map_err(io_to_rpc)?;
    if let Some(sp) = staging.parent() {
        let _ = fs::remove_dir(sp);
    }
    let _ = fs::remove_dir(staging_root);
    Ok(())
}

fn dedup_copy_previous_engines(
    candidates: &[Value],
    work_engines_dir: &Path,
    library_name: &str,
) -> RpcResult<Map<String, Value>> {
    let mut copies = Map::new();
    let mut seen: HashSet<String> = HashSet::new();
    for entry in candidates {
        let Some(arr) = entry.as_array() else {
            continue;
        };
        if arr.len() != 2 {
            continue;
        }
        let label = arr[0].as_str().unwrap_or_default();
        let src = Path::new(arr[1].as_str().unwrap_or_default());
        let digest = sha256_file(src)?;
        if !seen.insert(digest) {
            continue;
        }
        let target = work_engines_dir.join(label).join("tofu-db");
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(io_to_rpc)?;
        }
        fs::copy(src, &target).map_err(io_to_rpc)?;
        if let Some(src_parent) = src.parent() {
            let src_lib = src_parent.join(library_name);
            if src_lib.is_file() {
                if let Some(dst_parent) = target.parent() {
                    fs::copy(&src_lib, dst_parent.join(library_name)).map_err(io_to_rpc)?;
                }
            }
        }
        copies.insert(
            label.to_owned(),
            Value::String(target.to_string_lossy().into_owned()),
        );
    }
    Ok(copies)
}

// ── Companion crate fingerprinting & atomic executable staging (checkout_tasks.py) ──

pub fn companion_source_fingerprint(checkout: &Path, spec: &Value) -> RpcResult<String> {
    let crate_rel = spec
        .get("crate_rel")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::key_error("crate_rel"))?;
    let bin_name = spec
        .get("bin_name")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::key_error("bin_name"))?;
    let crate_dir = checkout.join(crate_rel);
    let mut files: Vec<(String, PathBuf)> = Vec::new();

    for name in ["Cargo.toml", "Cargo.lock", "build.rs"] {
        let candidate = crate_dir.join(name);
        if candidate.is_file() {
            files.push((format!("{crate_rel}/{name}"), candidate));
        }
    }
    let src_dir = crate_dir.join("src");
    if src_dir.is_dir() {
        for entry_res in WalkDir::new(&src_dir) {
            let entry = entry_res.map_err(|e| RpcError::os_error(e.to_string()))?;
            if entry.path().is_file() {
                let rel = entry
                    .path()
                    .strip_prefix(checkout)
                    .map_err(|e| RpcError::os_error(e.to_string()))?;
                files.push((rel_posix(rel), entry.path().to_path_buf()));
            }
        }
    }
    if let Some(extras) = spec.get("extra_inputs").and_then(Value::as_array) {
        for item in extras {
            if let Some(rel) = item.as_str() {
                let candidate = checkout.join(rel);
                if candidate.is_file() {
                    files.push((rel.to_owned(), candidate));
                }
            }
        }
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));

    let mut hasher = Sha256::new();
    hasher.update(b"tofu-cert-companion-v1\0");
    hasher.update(bin_name.as_bytes());
    hasher.update(b"\0");
    for (rel, path) in files {
        let data = fs::read(&path).map_err(io_to_rpc)?;
        hasher.update(rel.as_bytes());
        hasher.update(b"\0");
        hasher.update((data.len() as u64).to_le_bytes());
        hasher.update(&data);
    }
    Ok(hex::encode(hasher.finalize()))
}

pub fn stage_executable(source: &Path, destination: &Path) -> RpcResult<()> {
    let parent = destination
        .parent()
        .ok_or_else(|| RpcError::value_error("destination has no parent directory"))?;
    fs::create_dir_all(parent).map_err(io_to_rpc)?;
    let dest_name = destination
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("bin");
    let temp = parent.join(format!(".{dest_name}.{}.tmp", std::process::id()));
    let result = (|| -> RpcResult<()> {
        fs::copy(source, &temp).map_err(io_to_rpc)?;
        set_mode(&temp, 0o755)?;
        fs::rename(&temp, destination).map_err(io_to_rpc)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

fn plan_companion(checkout: &Path, build_root: &Path, spec: &Value, exe: &str) -> RpcResult<Value> {
    let crate_rel = spec
        .get("crate_rel")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::key_error("crate_rel"))?;
    let bin_name = spec
        .get("bin_name")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::key_error("bin_name"))?;
    let crate_dir = checkout.join(crate_rel);
    let manifest = crate_dir.join("Cargo.toml");
    if !manifest.is_file() {
        return Ok(json!({"skip": true}));
    }
    let fingerprint = companion_source_fingerprint(checkout, spec)?;
    let cache_dir = build_root.join("companions").join(bin_name);
    fs::create_dir_all(&cache_dir).map_err(io_to_rpc)?;
    let cached_artifact = cache_dir.join("artifacts").join(&fingerprint).join(exe);
    let checkout_target = crate_dir.join("target").join("release").join(exe);
    let target_dir = cache_dir.join("target");
    Ok(json!({
        "skip": false,
        "bin_name": bin_name,
        "crate_dir": crate_dir.to_string_lossy(),
        "manifest": manifest.to_string_lossy(),
        "fingerprint": fingerprint,
        "cache_dir": cache_dir.to_string_lossy(),
        "cached_artifact": cached_artifact.to_string_lossy(),
        "checkout_target": checkout_target.to_string_lossy(),
        "target_dir": target_dir.to_string_lossy(),
    }))
}

fn stage_candidate_artifacts(built: &Path, candidate_dir: &Path) -> RpcResult<String> {
    fs::create_dir_all(candidate_dir).map_err(io_to_rpc)?;
    let bin_name = built
        .file_name()
        .ok_or_else(|| RpcError::value_error("built binary has no filename"))?;
    let binary = candidate_dir.join(bin_name);
    fs::copy(built, &binary).map_err(io_to_rpc)?;
    if let Some(built_parent) = built.parent() {
        for lib in ["libtofu_db.so", "libtofu_db.dylib", "tofu_db.dll"] {
            let src_lib = built_parent.join(lib);
            if src_lib.is_file() {
                fs::copy(&src_lib, candidate_dir.join(lib)).map_err(io_to_rpc)?;
            }
        }
    }
    Ok(binary.to_string_lossy().into_owned())
}

fn cert_error(msg: impl Into<String>) -> RpcError {
    RpcError::custom("CertificationError", msg)
}

fn validate_prepare_paths(
    fixture_raw: &Path,
    work_root_opt: Option<&Path>,
    previous_raw: &[String],
) -> RpcResult<Value> {
    let fixture = fs::canonicalize(fixture_raw).unwrap_or_else(|_| fixture_raw.to_path_buf());
    if !fixture.join("CONTROL").is_file() || !fixture.join("payload-segments").is_dir() {
        return Err(cert_error(format!(
            "{} is not a settled TofuDB authority (CONTROL, payload-segments/)",
            fixture.display()
        )));
    }
    let work_root_raw = work_root_opt.ok_or_else(|| {
        cert_error("no local work root is available; pass --work-root on the fixture's filesystem")
    })?;
    fs::create_dir_all(work_root_raw).map_err(io_to_rpc)?;
    let work_root = fs::canonicalize(work_root_raw).map_err(io_to_rpc)?;
    #[cfg(unix)]
    {
        let fix_dev = fs::metadata(&fixture).map_err(io_to_rpc)?.dev();
        let wr_dev = fs::metadata(&work_root).map_err(io_to_rpc)?.dev();
        if wr_dev != fix_dev {
            return Err(cert_error(format!(
                "{} and the fixture {} are on different filesystems; snapshots hard-link the fixture instead of copying it, so pass --work-root on the fixture's filesystem",
                work_root.display(),
                fixture.display()
            )));
        }
    }
    let mut previous = Vec::with_capacity(previous_raw.len());
    for raw in previous_raw {
        let p = Path::new(raw);
        if !p.is_file() {
            return Err(cert_error(format!("--previous-engine {raw} is not a file")));
        }
        let resolved = fs::canonicalize(p).map_err(io_to_rpc)?;
        previous.push(resolved.to_string_lossy().into_owned());
    }
    Ok(json!({
        "fixture": fixture.to_string_lossy(),
        "work_root": work_root.to_string_lossy(),
        "previous_engines": previous,
    }))
}

fn build_certification_document(obj: &Map<String, Value>) -> RpcResult<Value> {
    let work_engines = Path::new(req_str(obj, "work_engines_dir")?);
    let fixture_dir = Path::new(req_str(obj, "fixture_dir")?);
    let mut prev_entries: Vec<(String, PathBuf)> = Vec::new();
    if work_engines.is_dir() {
        for entry_res in fs::read_dir(work_engines).map_err(io_to_rpc)? {
            let entry = entry_res.map_err(io_to_rpc)?;
            let bin = entry.path().join("tofu-db");
            if bin.is_file() {
                let label = entry.file_name().to_string_lossy().into_owned();
                prev_entries.push((label, bin));
            }
        }
    }
    prev_entries.sort_by(|a, b| a.0.cmp(&b.0));
    let mut previous_map = Map::new();
    for (label, bin) in prev_entries {
        previous_map.insert(
            label,
            json!({
                "path": bin.to_string_lossy(),
                "binary_sha256": sha256_file(&bin)?,
            }),
        );
    }
    let control_sha = sha256_file(&fixture_dir.join("CONTROL"))?;
    let passed = obj.get("passed").and_then(Value::as_bool).unwrap_or(false);
    Ok(json!({
        "format": obj.get("format").cloned().unwrap_or(Value::Null),
        "verdict": if passed { "pass" } else { "fail" },
        "source_sha256": obj.get("source_sha256").cloned().unwrap_or(Value::Null),
        "commit": obj.get("commit").cloned().unwrap_or(Value::Null),
        "storage_contract_sha256": obj.get("storage_contract_sha256").cloned().unwrap_or(Value::Null),
        "build_info": obj.get("build_info").cloned().unwrap_or(Value::Null),
        "previous_engines": Value::Object(previous_map),
        "fixture": {
            "path": fixture_dir.to_string_lossy(),
            "control_sha256": control_sha,
        },
        "checks": obj.get("checks").cloned().unwrap_or_else(|| json!([])),
        "certified_utc": obj.get("certified_utc").cloned().unwrap_or(Value::Null),
        "operator": obj.get("operator").cloned().unwrap_or_else(|| json!({})),
        "run": obj.get("run").cloned().unwrap_or_else(|| json!({})),
    }))
}

// ── RPC dispatcher ──

fn req_str<'a>(obj: &'a Map<String, Value>, key: &str) -> RpcResult<&'a str> {
    obj.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::type_error(format!("'{key}' must be a string")))
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    let obj = payload
        .as_object()
        .ok_or_else(|| RpcError::type_error("payload must be an object"))?;
    let empty = Map::new();
    match op {
        "snapshot_authority" => {
            snapshot_authority(
                Path::new(req_str(obj, "source")?),
                Path::new(req_str(obj, "target")?),
            )?;
            Ok(Value::Null)
        }
        "clean_stop_verdict" => {
            let log_text = req_str(obj, "log_text")?;
            let wal_sizes = obj
                .get("wal_sizes")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            let seed_present = obj
                .get("seed_present")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Ok(clean_stop_verdict(log_text, wal_sizes, seed_present))
        }
        "expected_rows" => {
            let (dec, nov) = expected_rows(req_str(obj, "source")?);
            Ok(json!([dec, nov]))
        }
        "drill_verdict" => {
            let probes = obj
                .get("probes")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            let legs = obj
                .get("legs")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(drill_verdict(probes, legs))
        }
        "parse_verify" => Ok(parse_verify(req_str(obj, "text")?)),
        "failed_test_files" => {
            let junit = Path::new(req_str(obj, "junit")?);
            let checkout = Path::new(req_str(obj, "checkout")?);
            let sel: Option<Vec<String>> = match obj.get("selection") {
                None | Some(Value::Null) => None,
                Some(Value::Array(arr)) => Some(
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect(),
                ),
                _ => return Err(RpcError::type_error("selection must be list or null")),
            };
            let files = failed_test_files(junit, checkout, sel.as_deref())?;
            Ok(json!(files))
        }
        "failing_testcases" => {
            let junit = Path::new(req_str(obj, "junit")?);
            let pairs: Vec<[String; 2]> = failing_testcases(junit)?
                .into_iter()
                .map(|(a, b)| [a, b])
                .collect();
            Ok(json!(pairs))
        }
        "require_recovered_testcases" => {
            let first = Path::new(req_str(obj, "first")?);
            let rerun = Path::new(req_str(obj, "rerun")?);
            let checkout = Path::new(req_str(obj, "checkout")?);
            let sel: Vec<String> = obj
                .get("selection")
                .and_then(Value::as_array)
                .ok_or_else(|| RpcError::type_error("selection must be list"))?
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect();
            require_recovered_testcases(first, rerun, checkout, &sel)?;
            Ok(Value::Null)
        }
        "ff_native_evaluate_rerun" => {
            let first = Path::new(req_str(obj, "first_junit")?);
            let rerun = Path::new(req_str(obj, "rerun_junit")?);
            let checkout = Path::new(req_str(obj, "checkout")?);
            let serial_out = Path::new(req_str(obj, "serial_cases_out")?);
            let rerun_rc = obj
                .get("rerun_rc")
                .and_then(Value::as_i64)
                .ok_or_else(|| RpcError::type_error("rerun_rc must be integer"))?;
            let failed: Vec<String> = obj
                .get("failed")
                .and_then(Value::as_array)
                .ok_or_else(|| RpcError::type_error("failed must be list"))?
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect();
            ff_native_evaluate_rerun(first, rerun, checkout, &failed, rerun_rc, serial_out)
        }
        "parse_cargo_failures" => {
            let rc = obj
                .get("rc")
                .and_then(Value::as_i64)
                .ok_or_else(|| RpcError::type_error("rc must be integer"))?;
            let log_bytes = fs::read(Path::new(req_str(obj, "log_path")?)).map_err(io_to_rpc)?;
            let log_text = String::from_utf8_lossy(&log_bytes);
            Ok(parse_cargo_failures(rc, &log_text))
        }
        "cargo_rerun_passed" => {
            let rc = obj
                .get("rc")
                .and_then(Value::as_i64)
                .ok_or_else(|| RpcError::type_error("rc must be integer"))?;
            let log_bytes = fs::read(Path::new(req_str(obj, "log_path")?)).map_err(io_to_rpc)?;
            let log_text = String::from_utf8_lossy(&log_bytes);
            Ok(Value::Bool(cargo_rerun_passed(rc, &log_text)))
        }
        "stage_publish_record" => {
            let staged = stage_publish_record(
                Path::new(req_str(obj, "staging_root")?),
                req_str(obj, "final_parent_name")?,
                req_str(obj, "final_name")?,
                Path::new(req_str(obj, "engine_dir")?),
                obj.get("document").unwrap_or(&Value::Null),
                req_str(obj, "binary_name")?,
                req_str(obj, "library_name")?,
                req_str(obj, "record_file")?,
            )?;
            Ok(Value::String(staged))
        }
        "finalize_publish_record" => {
            finalize_publish_record(
                Path::new(req_str(obj, "staging_root")?),
                Path::new(req_str(obj, "staging")?),
                Path::new(req_str(obj, "final_dir")?),
            )?;
            Ok(Value::Null)
        }
        "dedup_copy_previous_engines" => {
            let cands = obj
                .get("candidates")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let map = dedup_copy_previous_engines(
                cands,
                Path::new(req_str(obj, "work_engines_dir")?),
                req_str(obj, "library_name")?,
            )?;
            Ok(Value::Object(map))
        }
        "companion_source_fingerprint" => {
            let checkout = Path::new(req_str(obj, "checkout")?);
            let spec = obj.get("spec").ok_or_else(|| RpcError::key_error("spec"))?;
            Ok(Value::String(companion_source_fingerprint(checkout, spec)?))
        }
        "stage_executable" => {
            stage_executable(
                Path::new(req_str(obj, "source")?),
                Path::new(req_str(obj, "destination")?),
            )?;
            Ok(Value::Null)
        }
        "plan_companion" => plan_companion(
            Path::new(req_str(obj, "checkout")?),
            Path::new(req_str(obj, "build_root")?),
            obj.get("spec").ok_or_else(|| RpcError::key_error("spec"))?,
            req_str(obj, "exe")?,
        ),
        "try_stage_cached_companion" => {
            let cached = Path::new(req_str(obj, "cached_artifact")?);
            let target = Path::new(req_str(obj, "checkout_target")?);
            let fingerprint = req_str(obj, "fingerprint")?;
            if is_executable_file(cached) {
                stage_executable(cached, target)?;
                Ok(json!({
                    "hit": true,
                    "report": {
                        "binary": target.to_string_lossy(),
                        "source_sha256": fingerprint,
                        "cached": true,
                    },
                }))
            } else {
                Ok(json!({"hit": false}))
            }
        }
        "finalize_companion_build" => {
            let built = Path::new(req_str(obj, "built")?);
            let cached = Path::new(req_str(obj, "cached_artifact")?);
            let target = Path::new(req_str(obj, "checkout_target")?);
            let fingerprint = req_str(obj, "fingerprint")?;
            if !is_executable_file(built) {
                return Err(RpcError::runtime_error(format!(
                    "companion build did not produce executable {}",
                    built.display()
                )));
            }
            stage_executable(built, cached)?;
            stage_executable(cached, target)?;
            Ok(json!({
                "binary": target.to_string_lossy(),
                "source_sha256": fingerprint,
                "cached": false,
            }))
        }
        "stage_candidate_artifacts" => {
            let binary = stage_candidate_artifacts(
                Path::new(req_str(obj, "built")?),
                Path::new(req_str(obj, "candidate_dir")?),
            )?;
            Ok(Value::String(binary))
        }
        "ff_native_plan" => {
            let checkout = Path::new(req_str(obj, "checkout")?);
            let tests: Vec<String> = obj
                .get("tests")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let mut present = Vec::new();
            let mut missing = BTreeSet::new();
            for t in tests {
                if checkout.join(&t).exists() {
                    present.push(t);
                } else {
                    missing.insert(t);
                }
            }
            Ok(json!({
                "present": present,
                "missing": missing.into_iter().collect::<Vec<_>>(),
            }))
        }
        "finalize_rollback_drill" => {
            let probes = obj
                .get("probes")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            let legs = obj
                .get("legs")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let mut prev: Vec<String> = obj
                .get("previous")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            prev.sort();
            let out_path = Path::new(req_str(obj, "rollback_json")?);
            let mut res = drill_verdict(probes, legs);
            if let Some(summary) = res.get_mut(1).and_then(Value::as_object_mut) {
                summary.insert("previous_engines".to_owned(), json!(prev));
            }
            let mut legs_obj = Map::new();
            for item in legs {
                if let Some(arr) = item.as_array() {
                    if arr.len() == 3 {
                        let key = format!(
                            "{}/{}",
                            arr[0].as_str().unwrap_or_default(),
                            arr[1].as_str().unwrap_or_default()
                        );
                        legs_obj.insert(key, arr[2].clone());
                    }
                }
            }
            let raw_doc =
                json!({"probes": Value::Object(probes.clone()), "legs": Value::Object(legs_obj)});
            let indent_bytes = b" ";
            let formatter = serde_json::ser::PrettyFormatter::with_indent(indent_bytes);
            let mut buf = Vec::new();
            let mut ser = serde_json::Serializer::with_formatter(&mut buf, formatter);
            serde::Serialize::serialize(&raw_doc, &mut ser)
                .map_err(|e| RpcError::value_error(e.to_string()))?;
            fs::write(out_path, buf).map_err(io_to_rpc)?;
            Ok(res)
        }
        "build_document" => build_certification_document(obj),
        "validate_prepare_paths" => {
            let prev: Vec<String> = obj
                .get("previous_engines")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let wr = obj.get("work_root").and_then(Value::as_str).map(Path::new);
            validate_prepare_paths(Path::new(req_str(obj, "fixture")?), wr, &prev)
        }
        "build_lane_argv" => {
            let checkout = Path::new(req_str(obj, "checkout")?);
            let junit = req_str(obj, "junit")?;
            let workers = req_str(obj, "workers")?;
            let mut argv = vec![
                checkout
                    .join(".venv/bin/python3")
                    .to_string_lossy()
                    .into_owned(),
                "-m".to_owned(),
                "pytest".to_owned(),
                "-p".to_owned(),
                "no:cacheprovider".to_owned(),
                "-rfEs".to_owned(),
                "--continue-on-collection-errors".to_owned(),
                format!("--junitxml={junit}"),
            ];
            if workers != "0" {
                argv.push("-n".to_owned());
                argv.push(workers.to_owned());
            }
            if let Some(extra) = obj.get("pytest_args").and_then(Value::as_array) {
                for a in extra {
                    if let Some(s) = a.as_str() {
                        argv.push(s.to_owned());
                    }
                }
            }
            Ok(json!(argv))
        }
        _ => Err(RpcError::value_error(format!(
            "unknown scripts.engine_certification op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_stop_verdict_checks_timeout_checkpoint_wal_and_seed() {
        let done = r#"{"level":"info","message":"step=authority_checkpoint state=done elapsed_ms=809","source":"tofu-db","target":"shutdown_timing"}"#;
        let wal_zero: Map<String, Value> =
            [("active-1.wal".into(), json!(0))].into_iter().collect();
        let wal_dirty: Map<String, Value> =
            [("active-1.wal".into(), json!(4096))].into_iter().collect();
        assert_eq!(clean_stop_verdict(done, &wal_zero, true)[0], true);
        assert_eq!(clean_stop_verdict(done, &wal_dirty, true)[0], false);
        assert_eq!(clean_stop_verdict(done, &wal_zero, false)[0], false);
        assert_eq!(
            clean_stop_verdict(
                &format!("{done}\nchild_exit state=timeout"),
                &wal_zero,
                true
            )[0],
            false
        );
    }

    #[test]
    fn parse_verify_extracts_verdict_and_missing_blocks() {
        let line = "format=tofu-db.verify.v1 verdict=ok missing_blocks=0";
        assert_eq!(
            parse_verify(line),
            json!({"verdict": "ok", "missing_blocks": 0})
        );
        assert_eq!(
            parse_verify("verify failed"),
            json!({"verdict": null, "missing_blocks": null})
        );
    }

    #[test]
    fn cargo_failure_and_rerun_parsers_handle_complete_and_empty_runs() {
        let log = "failures:\n    a::b\n    c::d\n\ntest result: FAILED. 10 passed; 2 failed; 0 ignored;\n";
        let res = parse_cargo_failures(101, log);
        assert_eq!(res["eligible"], true);
        assert_eq!(res["names"], json!(["a::b", "c::d"]));
        assert_eq!(parse_cargo_failures(1, log)["eligible"], false);

        assert!(cargo_rerun_passed(
            0,
            "test result: ok. 1 passed; 0 failed;"
        ));
        assert!(!cargo_rerun_passed(
            0,
            "test result: ok. 0 passed; 0 failed;"
        ));
        assert!(!cargo_rerun_passed(
            101,
            "test result: FAILED. 0 passed; 1 failed;"
        ));
    }

    #[test]
    fn xml_parser_handles_pytest_junit_and_rejects_malformed() {
        let xml = r#"<?xml version="1.0" encoding="utf-8"?><testsuites><testsuite tests="2" failures="1" errors="0" skipped="1"><testcase classname="tests.a" name="test_one"><failure message="a &lt; b">body</failure></testcase><testcase classname="tests.a" name="test_two"><skipped type="pytest.xfail"/></testcase></testsuite></testsuites>"#;
        let root = XmlParser::new(xml).parse_document().expect("valid xml");
        assert_eq!(root.tag, "testsuites");
        assert_eq!(root.count_tag("testcase"), 2);
        assert_eq!(root.count_tag("failure"), 1);
        assert_eq!(root.count_tag("skipped"), 1);
        assert!(XmlParser::new("<testsuites><testsuite>")
            .parse_document()
            .is_err());
    }
}
