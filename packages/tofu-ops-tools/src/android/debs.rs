#![forbid(unsafe_code)]
//! Debian archive metadata, version comparison (Policy §5.6.12), dependency
//! closure, dpkg path filters, triggers, diversions, and status merging.

use crate::error::{RpcError, RpcResult};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fs;
use std::sync::OnceLock;

use super::{req_bool, req_str};

/// Fields dpkg writes into the status file, in dpkg's own order
/// (`lib/dpkg/parse.c fieldinfos[]`); any other control field follows.
pub const STATUS_FIELD_ORDER: &[&str] = &[
    "Package",
    "Essential",
    "Protected",
    "Status",
    "Priority",
    "Section",
    "Installed-Size",
    "Origin",
    "Maintainer",
    "Bugs",
    "Architecture",
    "Multi-Arch",
    "Source",
    "Version",
    "Config-Version",
    "Replaces",
    "Provides",
    "Depends",
    "Pre-Depends",
    "Recommends",
    "Suggests",
    "Breaks",
    "Conflicts",
    "Enhances",
    "Conffiles",
    "Description",
    "Triggers-Pending",
    "Triggers-Awaited",
];

fn archive_error(msg: impl Into<String>) -> RpcError {
    RpcError::custom("ArchiveError", msg)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Relation {
    pub name: String,
    pub operator: String,
    pub version: String,
}

#[derive(Debug, Clone)]
pub struct Candidate {
    pub stanza: Map<String, Value>,
    pub suite: String,
}

impl Candidate {
    pub fn name(&self) -> RpcResult<&str> {
        self.stanza
            .get("Package")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::key_error("Package"))
    }

    pub fn version(&self) -> RpcResult<&str> {
        self.stanza
            .get("Version")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::key_error("Version"))
    }

    pub fn to_value(&self) -> Value {
        json!({
            "stanza": Value::Object(self.stanza.clone()),
            "suite": self.suite,
        })
    }
}

#[derive(Debug, Clone, Default)]
pub struct Installed {
    pub versions: BTreeMap<String, String>,
    pub provides: BTreeMap<String, Vec<(String, String)>>,
}

impl Installed {
    pub fn add(&mut self, stanza: &Map<String, Value>) -> RpcResult<()> {
        let name = stanza
            .get("Package")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::key_error("Package"))?
            .to_string();
        let version = stanza
            .get("Version")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::key_error("Version"))?
            .to_string();
        self.versions.insert(name.clone(), version);
        for providers in self.provides.values_mut() {
            providers.retain(|(provider, _)| provider != &name);
        }
        let provides_raw = stanza.get("Provides").and_then(Value::as_str).unwrap_or("");
        for group in parse_relations_internal(provides_raw)? {
            for rel in group {
                self.provides
                    .entry(rel.name)
                    .or_default()
                    .push((name.clone(), rel.version));
            }
        }
        Ok(())
    }

    pub fn satisfies(&self, relation: &Relation) -> RpcResult<bool> {
        if let Some(version) = self.versions.get(&relation.name) {
            if relation.operator.is_empty()
                || version_satisfies_internal(version, &relation.operator, &relation.version)?
            {
                return Ok(true);
            }
        }
        if let Some(providers) = self.provides.get(&relation.name) {
            for (_provider, provided) in providers {
                if relation.operator.is_empty() {
                    return Ok(true);
                }
                if !provided.is_empty()
                    && version_satisfies_internal(provided, &relation.operator, &relation.version)?
                {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    pub fn to_value(&self) -> Value {
        let mut versions_map = Map::new();
        for (k, v) in &self.versions {
            versions_map.insert(k.clone(), Value::String(v.clone()));
        }
        let mut provides_map = Map::new();
        for (k, v) in &self.provides {
            let rows: Vec<Value> = v.iter().map(|(prov, ver)| json!([prov, ver])).collect();
            provides_map.insert(k.clone(), Value::Array(rows));
        }
        json!({
            "versions": Value::Object(versions_map),
            "provides": Value::Object(provides_map),
        })
    }
}

// ── deb822 ──────────────────────────────────────────────────────────────

pub fn parse_deb822_internal(text: &str) -> RpcResult<Vec<Map<String, Value>>> {
    let mut stanzas: Vec<Map<String, Value>> = Vec::new();
    let mut current: Map<String, Value> = Map::new();
    let mut key: Option<String> = None;

    for line in text.lines() {
        if line.trim().is_empty() {
            if !current.is_empty() {
                stanzas.push(std::mem::take(&mut current));
            }
            key = None;
            continue;
        }
        if line.starts_with(' ') || line.starts_with('\t') {
            let Some(ref k) = key else {
                return Err(archive_error(format!(
                    "continuation line without a field: {line:?}"
                )));
            };
            if let Some(Value::String(existing)) = current.get_mut(k) {
                existing.push('\n');
                existing.push_str(line);
            }
            continue;
        }
        let Some((name, value)) = line.split_once(':') else {
            return Err(archive_error(format!("malformed deb822 line: {line:?}")));
        };
        let field_name = name.trim().to_string();
        current.insert(field_name.clone(), Value::String(value.trim().to_string()));
        key = Some(field_name);
    }
    if !current.is_empty() {
        stanzas.push(current);
    }
    Ok(stanzas)
}

pub fn format_deb822_internal(stanza: &Map<String, Value>) -> RpcResult<String> {
    let mut lines: Vec<String> = Vec::new();
    for (name, val) in stanza {
        let value = val
            .as_str()
            .ok_or_else(|| RpcError::type_error("deb822 field value must be a string"))?;
        let mut parts = value.split('\n');
        let head = parts.next().unwrap_or("");
        if !head.is_empty() {
            lines.push(format!("{name}: {head}").trim_end().to_string());
        } else {
            lines.push(format!("{name}:"));
        }
        for rest in parts {
            lines.push(rest.to_string());
        }
    }
    let mut out = lines.join("\n");
    out.push('\n');
    Ok(out)
}

pub fn order_status_fields_internal(stanza: &Map<String, Value>) -> Map<String, Value> {
    let mut ordered = Map::new();
    for &field in STATUS_FIELD_ORDER {
        if let Some(val) = stanza.get(field) {
            ordered.insert(field.to_string(), val.clone());
        }
    }
    for (k, v) in stanza {
        if !ordered.contains_key(k) {
            ordered.insert(k.clone(), v.clone());
        }
    }
    ordered
}

pub fn op_parse_deb822(payload: &Value) -> RpcResult<Value> {
    let text = req_str(payload, "text")?;
    let stanzas = parse_deb822_internal(text)?;
    Ok(Value::Array(
        stanzas.into_iter().map(Value::Object).collect(),
    ))
}

pub fn op_format_deb822(payload: &Value) -> RpcResult<Value> {
    let stanza = payload
        .get("stanza")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::type_error("stanza must be an object"))?;
    Ok(Value::String(format_deb822_internal(stanza)?))
}

pub fn op_order_status_fields(payload: &Value) -> RpcResult<Value> {
    let stanza = payload
        .get("stanza")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::type_error("stanza must be an object"))?;
    Ok(Value::Object(order_status_fields_internal(stanza)))
}

// ── versions (Debian Policy §5.6.12) ────────────────────────────────────

fn order_char(c: char) -> i32 {
    if c.is_ascii_digit() {
        0
    } else if c.is_ascii_alphabetic() {
        c as i32
    } else if c == '~' {
        -1
    } else {
        (c as i32) + 256
    }
}

fn verrevcmp(a: &str, b: &str) -> i32 {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let (mut i, mut j) = (0usize, 0usize);
    while i < a.len() || j < b.len() {
        let mut first_diff: i32 = 0;
        while (i < a.len() && !a[i].is_ascii_digit()) || (j < b.len() && !b[j].is_ascii_digit()) {
            let left = if i < a.len() { order_char(a[i]) } else { 0 };
            let right = if j < b.len() { order_char(b[j]) } else { 0 };
            if left != right {
                return if left < right { -1 } else { 1 };
            }
            i += 1;
            j += 1;
        }
        while i < a.len() && a[i] == '0' {
            i += 1;
        }
        while j < b.len() && b[j] == '0' {
            j += 1;
        }
        while i < a.len() && j < b.len() && a[i].is_ascii_digit() && b[j].is_ascii_digit() {
            if first_diff == 0 {
                first_diff = (a[i] as i32) - (b[j] as i32);
            }
            i += 1;
            j += 1;
        }
        if i < a.len() && a[i].is_ascii_digit() {
            return 1;
        }
        if j < b.len() && b[j].is_ascii_digit() {
            return -1;
        }
        if first_diff != 0 {
            return if first_diff < 0 { -1 } else { 1 };
        }
    }
    0
}

fn split_version(version: &str) -> RpcResult<(i64, &str, &str)> {
    let (epoch_str, rest) = match version.split_once(':') {
        Some((ep, r)) => (ep, r),
        None => ("0", version),
    };
    let epoch = if epoch_str.is_empty() {
        0
    } else {
        epoch_str
            .parse::<i64>()
            .map_err(|_| RpcError::value_error(format!("invalid epoch in version: {version:?}")))?
    };
    let (upstream, revision) = match rest.rsplit_once('-') {
        Some((u, r)) => (u, r),
        None => (rest, ""),
    };
    Ok((epoch, upstream, revision))
}

pub fn compare_debian_versions_internal(left: &str, right: &str) -> RpcResult<i32> {
    let a = split_version(left)?;
    let b = split_version(right)?;
    if a.0 != b.0 {
        return Ok(if a.0 < b.0 { -1 } else { 1 });
    }
    let up = verrevcmp(a.1, b.1);
    if up != 0 {
        return Ok(up);
    }
    Ok(verrevcmp(a.2, b.2))
}

pub fn version_satisfies_internal(version: &str, operator: &str, wanted: &str) -> RpcResult<bool> {
    let cmp = compare_debian_versions_internal(version, wanted)?;
    match operator {
        "<<" => Ok(cmp < 0),
        "<=" => Ok(cmp <= 0),
        "=" => Ok(cmp == 0),
        ">=" => Ok(cmp >= 0),
        ">>" => Ok(cmp > 0),
        _ => Err(RpcError::key_error(operator)),
    }
}

pub fn op_compare_debian_versions(payload: &Value) -> RpcResult<Value> {
    let left = req_str(payload, "left")?;
    let right = req_str(payload, "right")?;
    Ok(json!(compare_debian_versions_internal(left, right)?))
}

pub fn op_version_satisfies(payload: &Value) -> RpcResult<Value> {
    let version = req_str(payload, "version")?;
    let operator = req_str(payload, "operator")?;
    let wanted = req_str(payload, "wanted")?;
    Ok(Value::Bool(version_satisfies_internal(
        version, operator, wanted,
    )?))
}

// ── relations ───────────────────────────────────────────────────────────

fn relation_regex() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(
            r"^(?P<name>[a-z0-9][a-z0-9+.\-]*)(?::(?P<arch>[a-z0-9\-]+))?\s*(?:\((?P<op><<|<=|=|>=|>>)\s*(?P<version>[^)\s]+)\s*\))?\s*(?:\[[^\]]*\])?\s*(?:<[^>]*>)?$",
        )
        .expect("valid relation regex")
    })
}

pub fn parse_relations_internal(value: &str) -> RpcResult<Vec<Vec<Relation>>> {
    let re = relation_regex();
    let normalized = value.replace('\n', " ");
    let mut groups: Vec<Vec<Relation>> = Vec::new();
    for part in normalized.split(',') {
        let group_str = part.trim();
        if group_str.is_empty() {
            continue;
        }
        let mut alternatives: Vec<Relation> = Vec::new();
        for alternative in group_str.split('|') {
            let trimmed = alternative.trim();
            let Some(caps) = re.captures(trimmed) else {
                return Err(archive_error(format!("unparsable relation {trimmed:?}")));
            };
            let name = caps
                .name("name")
                .map(|m| m.as_str().to_string())
                .unwrap_or_default();
            let operator = caps
                .name("op")
                .map(|m| m.as_str().to_string())
                .unwrap_or_default();
            let version = caps
                .name("version")
                .map(|m| m.as_str().to_string())
                .unwrap_or_default();
            alternatives.push(Relation {
                name,
                operator,
                version,
            });
        }
        groups.push(alternatives);
    }
    Ok(groups)
}

pub fn op_parse_relations(payload: &Value) -> RpcResult<Value> {
    let value = req_str(payload, "value")?;
    let groups = parse_relations_internal(value)?;
    let out: Vec<Value> = groups
        .into_iter()
        .map(|g| {
            Value::Array(
                g.into_iter()
                    .map(|r| {
                        json!({
                            "name": r.name,
                            "operator": r.operator,
                            "version": r.version,
                        })
                    })
                    .collect(),
            )
        })
        .collect();
    Ok(Value::Array(out))
}

// ── InRelease SHA256 ────────────────────────────────────────────────────

pub fn op_inrelease_sha256(payload: &Value) -> RpcResult<Value> {
    let text = req_str(payload, "text")?;
    let body = text
        .split_once("-----BEGIN PGP SIGNATURE-----")
        .map_or(text, |(b, _)| b);
    let body = if body.contains("-----BEGIN PGP SIGNED MESSAGE-----") {
        body.split_once("\n\n")
            .ok_or_else(|| archive_error("malformed clearsigned InRelease header"))?
            .1
    } else {
        body
    };
    let stanzas = parse_deb822_internal(body)?;
    if stanzas.len() != 1 {
        return Err(RpcError::value_error(format!(
            "expected exactly 1 Release stanza, got {}",
            stanzas.len()
        )));
    }
    let release = &stanzas[0];
    let mut table = Map::new();
    if let Some(sha_block) = release.get("SHA256").and_then(Value::as_str) {
        for line in sha_block.split('\n') {
            let fields: Vec<&str> = line.split_whitespace().collect();
            if fields.len() == 3 {
                let size: u64 = fields[1].parse().map_err(|_| {
                    RpcError::value_error(format!(
                        "invalid size in InRelease SHA256: {}",
                        fields[1]
                    ))
                })?;
                table.insert(fields[2].to_string(), json!([fields[0], size]));
            }
        }
    }
    Ok(Value::Object(table))
}

// ── installed, candidates, closure ──────────────────────────────────────

pub fn installed_from_status_internal(text: &str) -> RpcResult<Installed> {
    let mut installed = Installed::default();
    for stanza in parse_deb822_internal(text)? {
        let status = stanza.get("Status").and_then(Value::as_str).unwrap_or("");
        if status.ends_with(" installed") {
            installed.add(&stanza)?;
        }
    }
    Ok(installed)
}

pub fn op_installed_from_status(payload: &Value) -> RpcResult<Value> {
    let text = req_str(payload, "text")?;
    let installed = installed_from_status_internal(text)?;
    Ok(installed.to_value())
}

pub fn best_candidates_internal(
    indexes: &BTreeMap<String, Vec<Map<String, Value>>>,
    architecture: &str,
) -> RpcResult<BTreeMap<String, Candidate>> {
    let mut best: BTreeMap<String, Candidate> = BTreeMap::new();
    for (suite, stanzas) in indexes {
        for stanza in stanzas {
            let arch = stanza
                .get("Architecture")
                .and_then(Value::as_str)
                .unwrap_or("");
            if arch != architecture && arch != "all" {
                continue;
            }
            let pkg = stanza
                .get("Package")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::key_error("Package"))?;
            let ver = stanza
                .get("Version")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::key_error("Version"))?;
            let replace = match best.get(pkg) {
                None => true,
                Some(current) => compare_debian_versions_internal(ver, current.version()?)? > 0,
            };
            if replace {
                best.insert(
                    pkg.to_string(),
                    Candidate {
                        stanza: stanza.clone(),
                        suite: suite.clone(),
                    },
                );
            }
        }
    }
    Ok(best)
}

pub fn parse_indexes_value(val: &Value) -> RpcResult<BTreeMap<String, Vec<Map<String, Value>>>> {
    let obj = val
        .as_object()
        .ok_or_else(|| RpcError::type_error("indexes must be an object"))?;
    let mut out = BTreeMap::new();
    for (suite, list_val) in obj {
        let arr = list_val
            .as_array()
            .ok_or_else(|| RpcError::type_error("suite index must be an array"))?;
        let mut stanzas = Vec::with_capacity(arr.len());
        for item in arr {
            let map = item
                .as_object()
                .ok_or_else(|| RpcError::type_error("stanza must be an object"))?;
            stanzas.push(map.clone());
        }
        out.insert(suite.clone(), stanzas);
    }
    Ok(out)
}

pub fn op_best_candidates(payload: &Value) -> RpcResult<Value> {
    let indexes_val = payload
        .get("indexes")
        .ok_or_else(|| RpcError::value_error("missing indexes"))?;
    let architecture = req_str(payload, "architecture")?;
    let indexes = parse_indexes_value(indexes_val)?;
    let best = best_candidates_internal(&indexes, architecture)?;
    let mut out = Map::new();
    for (pkg, cand) in best {
        out.insert(pkg, cand.to_value());
    }
    Ok(Value::Object(out))
}

pub fn resolve_closure_internal(
    requested: &[String],
    installed: &Installed,
    candidates: &BTreeMap<String, Candidate>,
) -> RpcResult<Vec<Candidate>> {
    let mut chosen: BTreeMap<String, Candidate> = BTreeMap::new();
    let mut state = installed.clone();
    let mut queue: VecDeque<String> = requested
        .iter()
        .filter(|name| !installed.versions.contains_key(name.as_str()))
        .cloned()
        .collect();

    while let Some(name) = queue.pop_front() {
        if chosen.contains_key(&name) {
            continue;
        }
        let Some(candidate) = candidates.get(&name) else {
            return Err(archive_error(format!(
                "package {name} is not in the pinned indexes"
            )));
        };
        chosen.insert(name.clone(), candidate.clone());
        state.add(&candidate.stanza)?;
        let pre_depends = candidate
            .stanza
            .get("Pre-Depends")
            .and_then(Value::as_str)
            .unwrap_or("");
        let depends = candidate
            .stanza
            .get("Depends")
            .and_then(Value::as_str)
            .unwrap_or("");
        let mut relations = parse_relations_internal(pre_depends)?;
        relations.extend(parse_relations_internal(depends)?);
        for group in relations {
            let mut satisfied = false;
            for relation in &group {
                if state.satisfies(relation)? {
                    satisfied = true;
                    break;
                }
            }
            if satisfied {
                continue;
            }
            let mut picked: Option<String> = None;
            for relation in &group {
                if let Some(cand) = candidates.get(&relation.name) {
                    if relation.operator.is_empty()
                        || version_satisfies_internal(
                            cand.version()?,
                            &relation.operator,
                            &relation.version,
                        )?
                    {
                        picked = Some(relation.name.clone());
                        break;
                    }
                }
            }
            let Some(pick_name) = picked else {
                return Err(archive_error(format!(
                    "{name}: no candidate satisfies {group:?}"
                )));
            };
            queue.push_back(pick_name);
        }
    }

    Ok(chosen.into_values().collect())
}

pub fn op_resolve_closure(payload: &Value) -> RpcResult<Value> {
    let requested_arr = payload
        .get("requested")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::type_error("requested must be a list"))?;
    let mut requested = Vec::with_capacity(requested_arr.len());
    for item in requested_arr {
        requested.push(
            item.as_str()
                .ok_or_else(|| RpcError::type_error("requested package name must be a string"))?
                .to_string(),
        );
    }

    let inst_obj = payload
        .get("installed")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::type_error("installed must be an object"))?;
    let mut installed = Installed::default();
    if let Some(vers) = inst_obj.get("versions").and_then(Value::as_object) {
        for (k, v) in vers {
            let ver = v
                .as_str()
                .ok_or_else(|| RpcError::type_error("installed version must be a string"))?;
            installed.versions.insert(k.clone(), ver.to_string());
        }
    }
    if let Some(provs) = inst_obj.get("provides").and_then(Value::as_object) {
        for (k, v) in provs {
            let arr = v
                .as_array()
                .ok_or_else(|| RpcError::type_error("provides value must be a list"))?;
            let mut rows = Vec::with_capacity(arr.len());
            for row in arr {
                let pair = row
                    .as_array()
                    .ok_or_else(|| RpcError::type_error("provides entry must be a pair"))?;
                if pair.len() != 2 {
                    return Err(RpcError::value_error("provides entry must have length 2"));
                }
                let p = pair[0]
                    .as_str()
                    .ok_or_else(|| RpcError::type_error("provider must be a string"))?;
                let ver = pair[1]
                    .as_str()
                    .ok_or_else(|| RpcError::type_error("provided version must be a string"))?;
                rows.push((p.to_string(), ver.to_string()));
            }
            installed.provides.insert(k.clone(), rows);
        }
    }

    let cand_obj = payload
        .get("candidates")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::type_error("candidates must be an object"))?;
    let mut candidates = BTreeMap::new();
    for (name, v) in cand_obj {
        let obj = v
            .as_object()
            .ok_or_else(|| RpcError::type_error("candidate must be an object"))?;
        let stanza = obj
            .get("stanza")
            .and_then(Value::as_object)
            .ok_or_else(|| RpcError::type_error("candidate.stanza must be an object"))?
            .clone();
        let suite = obj
            .get("suite")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::type_error("candidate.suite must be a string"))?
            .to_string();
        candidates.insert(name.clone(), Candidate { stanza, suite });
    }

    let result = resolve_closure_internal(&requested, &installed, &candidates)?;
    Ok(Value::Array(
        result.into_iter().map(|c| c.to_value()).collect(),
    ))
}

// ── dpkg path filter (fnmatchcase parity) ───────────────────────────────

enum GlobToken {
    Star,
    Any,
    Literal(char),
    Class {
        negated: bool,
        singles: Vec<char>,
        ranges: Vec<(char, char)>,
    },
}

fn compile_fnmatch(pattern: &str) -> Vec<GlobToken> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '*' => {
                if !matches!(tokens.last(), Some(GlobToken::Star)) {
                    tokens.push(GlobToken::Star);
                }
                i += 1;
            }
            '?' => {
                tokens.push(GlobToken::Any);
                i += 1;
            }
            '[' => {
                let mut j = i + 1;
                let negated = if j < chars.len() && chars[j] == '!' {
                    j += 1;
                    true
                } else {
                    false
                };
                let start = j;
                if j < chars.len() && chars[j] == ']' {
                    j += 1;
                }
                while j < chars.len() && chars[j] != ']' {
                    j += 1;
                }
                if j >= chars.len() {
                    tokens.push(GlobToken::Literal('['));
                    i += 1;
                } else {
                    let mut singles = Vec::new();
                    let mut ranges = Vec::new();
                    let mut k = start;
                    while k < j {
                        if k + 2 < j && chars[k + 1] == '-' {
                            ranges.push((chars[k], chars[k + 2]));
                            k += 3;
                        } else {
                            singles.push(chars[k]);
                            k += 1;
                        }
                    }
                    tokens.push(GlobToken::Class {
                        negated,
                        singles,
                        ranges,
                    });
                    i = j + 1;
                }
            }
            c => {
                tokens.push(GlobToken::Literal(c));
                i += 1;
            }
        }
    }
    tokens
}

pub fn fnmatchcase(name: &str, pattern: &str) -> bool {
    let s: Vec<char> = name.chars().collect();
    let tokens = compile_fnmatch(pattern);
    let mut dp = vec![false; s.len() + 1];
    dp[0] = true;
    for tok in &tokens {
        let mut next = vec![false; s.len() + 1];
        match tok {
            GlobToken::Star => {
                let mut seen = false;
                for idx in 0..=s.len() {
                    if dp[idx] {
                        seen = true;
                    }
                    next[idx] = seen;
                }
            }
            GlobToken::Any => {
                for idx in 0..s.len() {
                    if dp[idx] {
                        next[idx + 1] = true;
                    }
                }
            }
            GlobToken::Literal(ch) => {
                for idx in 0..s.len() {
                    if dp[idx] && s[idx] == *ch {
                        next[idx + 1] = true;
                    }
                }
            }
            GlobToken::Class {
                negated,
                singles,
                ranges,
            } => {
                for idx in 0..s.len() {
                    if dp[idx] {
                        let c = s[idx];
                        let matched = singles.contains(&c)
                            || ranges.iter().any(|&(lo, hi)| lo <= c && c <= hi);
                        if matched != *negated {
                            next[idx + 1] = true;
                        }
                    }
                }
            }
        }
        dp = next;
    }
    dp[s.len()]
}

pub fn op_path_filter_parse(payload: &Value) -> RpcResult<Value> {
    let mut rules: Vec<Value> = Vec::new();
    let mut texts: Vec<String> = Vec::new();
    if let Some(paths) = payload.get("paths").and_then(Value::as_array) {
        for p in paths {
            let path = p
                .as_str()
                .ok_or_else(|| RpcError::type_error("path must be a string"))?;
            let content = fs::read_to_string(path)
                .map_err(|e| RpcError::os_error(format!("failed reading {path}: {e}")))?;
            texts.push(content);
        }
    }
    if let Some(raw_texts) = payload.get("texts").and_then(Value::as_array) {
        for t in raw_texts {
            let s = t
                .as_str()
                .ok_or_else(|| RpcError::type_error("text must be a string"))?;
            texts.push(s.to_string());
        }
    }
    for text in texts {
        for line in text.lines() {
            let trimmed = line.trim();
            if let Some((option, value)) = trimmed.split_once('=') {
                if (option == "path-exclude" || option == "path-include") && !value.is_empty() {
                    rules.push(json!([option == "path-include", value.trim()]));
                }
            }
        }
    }
    Ok(Value::Array(rules))
}

pub fn op_path_filter_skips(payload: &Value) -> RpcResult<Value> {
    let path = req_str(payload, "path")?;
    let is_dir_or_sym = req_bool(payload, "is_dir_or_sym")?;
    let rules_arr = payload
        .get("rules")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::type_error("rules must be a list"))?;

    let mut rules: Vec<(bool, &str)> = Vec::with_capacity(rules_arr.len());
    for item in rules_arr {
        let pair = item
            .as_array()
            .ok_or_else(|| RpcError::type_error("rule must be a [bool, str] pair"))?;
        if pair.len() != 2 {
            return Err(RpcError::value_error("rule must have length 2"));
        }
        let include = pair[0]
            .as_bool()
            .ok_or_else(|| RpcError::type_error("rule[0] must be a bool"))?;
        let pattern = pair[1]
            .as_str()
            .ok_or_else(|| RpcError::type_error("rule[1] must be a string"))?;
        rules.push((include, pattern));
    }

    let absolute = format!("/{path}");
    let mut skip = false;
    for &(include, pattern) in &rules {
        if fnmatchcase(&absolute, pattern) {
            skip = !include;
        }
    }
    if skip && is_dir_or_sym {
        for &(include, pattern) in &rules {
            if !include {
                continue;
            }
            let literal = pattern
                .split(['*', '?', '[', '\\'])
                .next()
                .unwrap_or(pattern);
            if absolute.starts_with(literal) || literal.starts_with(&absolute) {
                return Ok(Value::Bool(false));
            }
        }
    }
    Ok(Value::Bool(skip))
}

// ── diversions, triggers, status merging ────────────────────────────────

pub fn op_parse_diversions(payload: &Value) -> RpcResult<Value> {
    let text = if let Some(t) = payload.get("text").and_then(Value::as_str) {
        t.to_string()
    } else if let Some(path) = payload.get("path").and_then(Value::as_str) {
        fs::read_to_string(path)
            .map_err(|e| RpcError::os_error(format!("failed reading {path}: {e}")))?
    } else {
        return Err(RpcError::value_error("missing text or path"));
    };
    let lines: Vec<&str> = text.lines().collect();
    let mut paths: BTreeSet<String> = BTreeSet::new();
    for chunk in lines.chunks_exact(3) {
        paths.insert(chunk[0].to_string());
    }
    Ok(Value::Array(paths.into_iter().map(Value::String).collect()))
}

pub fn op_parse_trigger_interests(payload: &Value) -> RpcResult<Value> {
    let packages = payload
        .get("packages")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::type_error("packages must be a list"))?;

    let mut existing_rows: HashMap<String, Vec<String>> = HashMap::new();
    if let Some(existing_paths) = payload.get("existing_paths").and_then(Value::as_object) {
        for (tree_path, source_val) in existing_paths {
            if let Some(src) = source_val.as_str() {
                let text = fs::read_to_string(src)
                    .map_err(|e| RpcError::os_error(format!("failed reading {src}: {e}")))?;
                existing_rows.insert(
                    tree_path.clone(),
                    text.lines().map(ToString::to_string).collect(),
                );
            }
        }
    }
    if let Some(existing_texts) = payload.get("existing_texts").and_then(Value::as_object) {
        for (tree_path, text_val) in existing_texts {
            if let Some(text) = text_val.as_str() {
                existing_rows.insert(
                    tree_path.clone(),
                    text.lines().map(ToString::to_string).collect(),
                );
            }
        }
    }

    let mut updated_paths: Vec<String> = Vec::new();
    let mut updated_set: HashSet<String> = HashSet::new();

    for pkg_val in packages {
        let pkg = pkg_val
            .as_object()
            .ok_or_else(|| RpcError::type_error("package entry must be an object"))?;
        let pkg_name = pkg
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::type_error("package.name must be a string"))?;
        let triggers_text = pkg
            .get("triggers")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::type_error("package.triggers must be a string"))?;

        for line in triggers_text.lines() {
            let before_comment = line.split_once('#').map_or(line, |(b, _)| b);
            let words: Vec<&str> = before_comment.split_whitespace().collect();
            if words.len() != 2 || !words[0].starts_with("interest") {
                continue;
            }
            let directive = words[0];
            let name = words[1];
            let suffix = if directive == "interest-noawait" {
                "/noawait"
            } else {
                ""
            };
            let (path, row) = if name.starts_with('/') {
                (
                    "var/lib/dpkg/triggers/File".to_string(),
                    format!("{name} {pkg_name}{suffix}"),
                )
            } else {
                (
                    format!("var/lib/dpkg/triggers/{name}"),
                    format!("{pkg_name}{suffix}"),
                )
            };
            let rows = existing_rows.entry(path.clone()).or_default();
            if !rows.contains(&row) {
                rows.push(row);
            }
            if updated_set.insert(path.clone()) {
                updated_paths.push(path);
            }
        }
    }

    let mut out = Map::new();
    for path in updated_paths {
        if let Some(rows) = existing_rows.get(&path) {
            let mut text = rows.join("\n");
            text.push('\n');
            out.insert(path, Value::String(text));
        }
    }
    Ok(Value::Object(out))
}

pub fn op_merge_status_stanzas(payload: &Value) -> RpcResult<Value> {
    let status_text = if let Some(t) = payload.get("status_text").and_then(Value::as_str) {
        t.to_string()
    } else if let Some(path) = payload.get("status_path").and_then(Value::as_str) {
        fs::read_to_string(path)
            .map_err(|e| RpcError::os_error(format!("failed reading {path}: {e}")))?
    } else {
        return Err(RpcError::value_error("missing status_text or status_path"));
    };

    let new_arr = payload
        .get("new_stanzas")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::type_error("new_stanzas must be a list"))?;
    let mut new_stanzas = Vec::with_capacity(new_arr.len());
    let mut new_names: HashSet<String> = HashSet::new();
    for item in new_arr {
        let map = item
            .as_object()
            .ok_or_else(|| RpcError::type_error("stanza must be an object"))?
            .clone();
        let pkg = map
            .get("Package")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::key_error("Package"))?
            .to_string();
        new_names.insert(pkg);
        new_stanzas.push(map);
    }

    let upgraded_arr = payload
        .get("upgraded")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::type_error("upgraded must be a list"))?;
    let mut upgraded: HashSet<String> = HashSet::new();
    for item in upgraded_arr {
        upgraded.insert(
            item.as_str()
                .ok_or_else(|| RpcError::type_error("upgraded entry must be a string"))?
                .to_string(),
        );
    }

    let existing = parse_deb822_internal(&status_text)?;
    let existing_names: HashSet<String> = existing
        .iter()
        .filter_map(|s| {
            s.get("Package")
                .and_then(Value::as_str)
                .map(ToString::to_string)
        })
        .collect();

    let mut clash: Vec<String> = new_names
        .iter()
        .filter(|n| !upgraded.contains(*n) && existing_names.contains(*n))
        .cloned()
        .collect();
    clash.sort();
    if !clash.is_empty() {
        return Err(archive_error(format!(
            "already registered in the base: {}",
            clash.join(", ")
        )));
    }

    let mut merged: Vec<Map<String, Value>> = existing
        .into_iter()
        .filter(|s| {
            s.get("Package")
                .and_then(Value::as_str)
                .is_none_or(|p| !upgraded.contains(p))
        })
        .collect();
    merged.extend(new_stanzas);
    merged.sort_by(|a, b| {
        let ka = (
            a.get("Package").and_then(Value::as_str).unwrap_or(""),
            a.get("Architecture").and_then(Value::as_str).unwrap_or(""),
        );
        let kb = (
            b.get("Package").and_then(Value::as_str).unwrap_or(""),
            b.get("Architecture").and_then(Value::as_str).unwrap_or(""),
        );
        ka.cmp(&kb)
    });

    let mut formatted = Vec::with_capacity(merged.len());
    for stanza in &merged {
        formatted.push(format_deb822_internal(&order_status_fields_internal(
            stanza,
        ))?);
    }
    Ok(Value::String(formatted.join("\n")))
}

// ── RFC 1321 MD5 (for dpkg Conffiles) & deb installation/removal planning ──

fn md5_hex(data: &[u8]) -> String {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76a_a478,
        0xe8c7_b756,
        0x2420_70db,
        0xc1bd_ceee,
        0xf57c_0faf,
        0x4787_c62a,
        0xa830_4613,
        0xfd46_9501,
        0x6980_98d8,
        0x8b44_f7af,
        0xffff_5bb1,
        0x895c_d7be,
        0x6b90_1122,
        0xfd98_7193,
        0xa679_438e,
        0x49b4_0821,
        0xf61e_2562,
        0xc040_b340,
        0x265e_5a51,
        0xe9b6_c7aa,
        0xd62f_105d,
        0x0244_1453,
        0xd8a1_e681,
        0xe7d3_fbc8,
        0x21e1_cde6,
        0xc337_07d6,
        0xf4d5_0d87,
        0x455a_14ed,
        0xa9e3_e905,
        0xfcef_a3f8,
        0x676f_02d9,
        0x8d2a_4c8a,
        0xfffa_3942,
        0x8771_f681,
        0x6d9d_6122,
        0xfde5_380c,
        0xa4be_ea44,
        0x4bde_cfa9,
        0xf6bb_4b60,
        0xbebf_bc70,
        0x289b_7ec6,
        0xeaa1_27fa,
        0xd4ef_3085,
        0x0488_1d05,
        0xd9d4_d039,
        0xe6db_99e5,
        0x1fa2_7cf8,
        0xc4ac_5665,
        0xf429_2244,
        0x432a_ff97,
        0xab94_23a7,
        0xfc93_a039,
        0x655b_59c3,
        0x8f0c_cc92,
        0xffef_f47d,
        0x8584_5dd1,
        0x6fa8_7e4f,
        0xfe2c_e6e0,
        0xa301_4314,
        0x4e08_11a1,
        0xf753_7e82,
        0xbd3a_f235,
        0x2ad7_d2bb,
        0xeb86_d391,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());

    let (mut a0, mut b0, mut c0, mut d0) = (
        0x6745_2301u32,
        0xefcd_ab89u32,
        0x98ba_dcfeu32,
        0x1032_5476u32,
    );

    for chunk in msg.chunks_exact(64) {
        let mut m = [0u32; 16];
        for (i, word) in m.iter_mut().enumerate() {
            let off = i * 4;
            *word =
                u32::from_le_bytes([chunk[off], chunk[off + 1], chunk[off + 2], chunk[off + 3]]);
        }
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | ((!b) & d), i),
                16..=31 => ((d & b) | ((!d) & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | (!d)), (7 * i) % 16),
            };
            let temp = d;
            d = c;
            c = b;
            let sum = a.wrapping_add(f).wrapping_add(K[i]).wrapping_add(m[g]);
            b = b.wrapping_add(sum.rotate_left(S[i]));
            a = temp;
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }

    let mut digest = [0u8; 16];
    digest[0..4].copy_from_slice(&a0.to_le_bytes());
    digest[4..8].copy_from_slice(&b0.to_le_bytes());
    digest[8..12].copy_from_slice(&c0.to_le_bytes());
    digest[12..16].copy_from_slice(&d0.to_le_bytes());
    hex::encode(digest)
}

pub fn op_plan_deb_registration(payload: &Value) -> RpcResult<Value> {
    let control_text = req_str(payload, "control_text")?;
    let architecture = req_str(payload, "architecture")?;
    let shipped = payload
        .get("shipped")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::type_error("shipped must be a list"))?;
    let conffiles_text = payload
        .get("conffiles_text")
        .and_then(Value::as_str)
        .unwrap_or("");
    let symlinks_obj = payload
        .get("symlinks")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::type_error("symlinks must be an object"))?;
    let files_obj = payload
        .get("file_sources")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::type_error("file_sources must be an object"))?;

    let stanzas = parse_deb822_internal(control_text)?;
    if stanzas.len() != 1 {
        return Err(RpcError::value_error(format!(
            "expected 1 control stanza, got {}",
            stanzas.len()
        )));
    }
    let control = &stanzas[0];
    let package = control
        .get("Package")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::key_error("Package"))?
        .to_string();
    let version = control
        .get("Version")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::key_error("Version"))?
        .to_string();
    let multi_arch = control
        .get("Multi-Arch")
        .and_then(Value::as_str)
        .unwrap_or("");
    let stem = if multi_arch == "same" {
        format!("{package}:{architecture}")
    } else {
        package.clone()
    };

    let mut listing = Vec::with_capacity(shipped.len() + 1);
    listing.push("/.".to_string());
    for item in shipped {
        let p = item
            .as_str()
            .ok_or_else(|| RpcError::type_error("shipped entry must be a string"))?;
        listing.push(format!("/{p}"));
    }
    let mut list_text = listing.join("\n");
    list_text.push('\n');

    let mut stanza = control.clone();
    stanza.insert(
        "Status".to_string(),
        Value::String("install ok installed".to_string()),
    );

    let conffiles: Vec<&str> = conffiles_text.split_whitespace().collect();
    if !conffiles.is_empty() {
        let mut symlinks = HashMap::with_capacity(symlinks_obj.len());
        for (k, v) in symlinks_obj {
            if let Some(s) = v.as_str() {
                symlinks.insert(k.clone(), s.to_string());
            }
        }
        let mut rows = Vec::with_capacity(conffiles.len());
        for conffile in conffiles {
            let trimmed = conffile.trim_start_matches('/');
            let resolved = super::tree::resolve_parent_internal(trimmed, &symlinks)?;
            let Some(source) = files_obj.get(&resolved).and_then(Value::as_str) else {
                return Err(archive_error(format!(
                    "{package}: conffile {conffile} is not a shipped file"
                )));
            };
            let data = fs::read(source)
                .map_err(|e| RpcError::os_error(format!("failed reading {source}: {e}")))?;
            rows.push(format!(" {conffile} {}", md5_hex(&data)));
        }
        stanza.insert(
            "Conffiles".to_string(),
            Value::String(format!("\n{}", rows.join("\n"))),
        );
    }

    Ok(json!({
        "name": package,
        "version": version,
        "stem": stem,
        "list_text": list_text,
        "status_stanza": Value::Object(stanza),
    }))
}

pub fn op_plan_remove_installed(payload: &Value) -> RpcResult<Value> {
    let list_path = req_str(payload, "list_path")?;
    let stem = req_str(payload, "stem")?;
    let symlinks_obj = payload
        .get("symlinks")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::type_error("symlinks must be an object"))?;
    let entry_types = payload
        .get("entry_types")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::type_error("entry_types must be an object"))?;

    let mut symlinks = HashMap::with_capacity(symlinks_obj.len());
    for (k, v) in symlinks_obj {
        if let Some(s) = v.as_str() {
            symlinks.insert(k.clone(), s.to_string());
        }
    }

    let text = fs::read_to_string(list_path)
        .map_err(|e| RpcError::os_error(format!("failed reading {list_path}: {e}")))?;
    let mut listed: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && *l != "/.")
        .collect();
    listed.sort_by(|a, b| b.cmp(a));

    let mut to_remove: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for path in listed {
        let resolved =
            super::tree::resolve_parent_internal(path.trim_start_matches('/'), &symlinks)?;
        if let Some(kind) = entry_types.get(&resolved).and_then(Value::as_str) {
            if kind != "dir" && seen.insert(resolved.clone()) {
                to_remove.push(resolved);
            }
        }
    }
    let prefix = format!("var/lib/dpkg/info/{stem}.");
    for path in entry_types.keys() {
        if path.starts_with(&prefix) && seen.insert(path.clone()) {
            to_remove.push(path.clone());
        }
    }
    Ok(Value::Array(
        to_remove.into_iter().map(Value::String).collect(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debian_version_order_matches_policy() {
        let pairs = [
            ("1.0~rc1", "1.0"),
            ("1.0", "1.0+b1"),
            ("2.0", "1:1.0"),
            ("1.0-1", "1.0-1ubuntu1"),
            ("5.38.2-3.2ubuntu0.4", "5.38.2-3.2ubuntu0.6"),
            ("2.39-0ubuntu8.8", "2.39-0ubuntu8.9"),
            ("1:2.43.0-1ubuntu7.3", "1:2.43.0-1ubuntu7.4"),
            ("1.0a", "1.0b"),
            ("1.0", "1.0.1"),
            ("0.17029-2", "0.17029-10"),
            ("2.4+20151223.gitfa8646d.1-2build7", "2.4+20151224-1"),
            ("1.0~~", "1.0~"),
            ("9", "10"),
            ("1.0-0", "1.0-1"),
        ];
        for (lo, hi) in pairs {
            assert_eq!(
                compare_debian_versions_internal(lo, hi).unwrap(),
                -1,
                "{lo} < {hi}"
            );
            assert_eq!(
                compare_debian_versions_internal(hi, lo).unwrap(),
                1,
                "{hi} > {lo}"
            );
            assert_eq!(
                compare_debian_versions_internal(lo, lo).unwrap(),
                0,
                "{lo} == {lo}"
            );
        }
    }

    #[test]
    fn deb822_roundtrip_keeps_continuations() {
        let text = "Package: a\nDescription: short\n long line\n .\n more\nVersion: 1\n";
        let stanzas = parse_deb822_internal(text).unwrap();
        assert_eq!(stanzas.len(), 1);
        assert_eq!(format_deb822_internal(&stanzas[0]).unwrap(), text);
    }

    #[test]
    fn relations_and_closure_work() {
        let groups =
            parse_relations_internal("libc6 (>= 2.38), perl:any, debconf (>= 0.5) | debconf-2.0")
                .unwrap();
        assert_eq!(groups.len(), 3);
        assert_eq!(
            groups[0][0],
            Relation {
                name: "libc6".into(),
                operator: ">=".into(),
                version: "2.38".into()
            }
        );
        assert_eq!(groups[1][0].name, "perl");
        assert_eq!(groups[2].len(), 2);

        let make_stanza = |name: &str, ver: &str, dep: &str| {
            let mut m = Map::new();
            m.insert("Package".into(), json!(name));
            m.insert("Version".into(), json!(ver));
            m.insert("Architecture".into(), json!("arm64"));
            if !dep.is_empty() {
                m.insert("Depends".into(), json!(dep));
            }
            m
        };
        let mut installed = Installed::default();
        installed
            .add(&make_stanza("perl-base", "5.38.2-3.2ubuntu0.4", ""))
            .unwrap();
        installed
            .add(&make_stanza("libc6", "2.39-0ubuntu8.8", ""))
            .unwrap();
        let mut candidates = BTreeMap::new();
        for s in [
            make_stanza(
                "git",
                "1:2.43.0-1",
                "libc6 (>= 2.38), perl, missing-virtual | liberror-perl",
            ),
            make_stanza(
                "perl",
                "5.38.2-3.2ubuntu0.6",
                "perl-base (= 5.38.2-3.2ubuntu0.6)",
            ),
            make_stanza("perl-base", "5.38.2-3.2ubuntu0.6", ""),
            make_stanza("liberror-perl", "0.17029-2", "perl:any"),
            make_stanza("libc6", "2.39-0ubuntu8.9", ""),
        ] {
            let name = s["Package"].as_str().unwrap().to_string();
            candidates.insert(
                name,
                Candidate {
                    stanza: s,
                    suite: "noble-security".into(),
                },
            );
        }
        let closure = resolve_closure_internal(&["git".into()], &installed, &candidates).unwrap();
        let names: Vec<&str> = closure.iter().map(|c| c.name().unwrap()).collect();
        assert_eq!(names, vec!["git", "liberror-perl", "perl", "perl-base"]);
    }

    #[test]
    fn path_filter_matches_dpkg_rules() {
        let rules = json!([
            [false, "/usr/share/man/*"],
            [false, "/usr/share/locale/*/LC_MESSAGES/*.mo"],
            [false, "/usr/share/doc/*"],
            [true, "/usr/share/doc/*/copyright"],
            [true, "/usr/share/doc/*/changelog.*"]
        ]);
        let cases = [
            ("usr/share/doc/git/README", false, true),
            ("usr/share/doc/git/copyright", false, false),
            ("usr/share/doc/git/changelog.Debian.gz", false, false),
            ("usr/share/doc/git", true, false),
            ("usr/share/doc/git/contrib", true, false),
            ("usr/share/man/man1", true, true),
            ("usr/share/man/man1/git.1.gz", false, true),
            ("usr/share/locale/de/LC_MESSAGES/git.mo", false, true),
            ("usr/bin/git", false, false),
        ];
        for (path, is_dir, expected) in cases {
            let got = op_path_filter_skips(&json!({
                "rules": rules,
                "path": path,
                "is_dir_or_sym": is_dir,
            }))
            .unwrap();
            assert_eq!(got, Value::Bool(expected), "path={path}");
        }
    }

    #[test]
    fn md5_matches_rfc1321_vectors() {
        assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(md5_hex(b"a"), "0cc175b9c0f1b6a831c399e269772661");
        assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(
            md5_hex(b"message digest"),
            "f96b697d7cb7938d525a2f31aaf161d0"
        );
        assert_eq!(md5_hex(b"setting=1\n"), "7d43cb06abb8273056a580aca18d8acb");
    }

    #[test]
    fn inrelease_sha256_parses_clearsigned() {
        let signed = "\
-----BEGIN PGP SIGNED MESSAGE-----
Hash: SHA512

Origin: Ubuntu
Suite: noble-updates
SHA256:
 aaaa 10 main/binary-arm64/Packages.xz
 bbbb 20 main/binary-arm64/Release
-----BEGIN PGP SIGNATURE-----
sig
-----END PGP SIGNATURE-----
";
        let got = op_inrelease_sha256(&json!({"text": signed})).unwrap();
        assert_eq!(got["main/binary-arm64/Packages.xz"], json!(["aaaa", 10]));
        assert_eq!(got["main/binary-arm64/Release"], json!(["bbbb", 20]));
    }
}
