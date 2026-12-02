//! Appendix evidence contract: structural + column-by-column table audit
//! (ports `lib/longform/documents/appendix.py`).

use crate::decimal_util::ExactDecimal;
use crate::json_util::{py_repr_str, py_repr_str_list, py_repr_value};
use crate::longform::latex_scan::{
    group_end_bytes, iter_section_headings, py_casefold, strip_latex_comments,
};
use crate::longform::provenance::{check_with_pool, SourcePool};
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::OnceLock;

pub const PLAN_FILE: &str = "appendix.json";
pub const SCHEMA: &str = "tofu.appendix-plan/v1";
pub const NOT_MEASURED: &str = "NOT-MEASURED";
pub const SECTION_KINDS: [&str; 12] = [
    "dataset",
    "hyperparameters",
    "prompts",
    "per-cell-results",
    "ablations",
    "compute",
    "proofs",
    "reproducibility",
    "qualitative",
    "error-analysis",
    "limitations",
    "other",
];
pub const EVIDENCE_KINDS: [&str; 7] = [
    "table",
    "figure",
    "data",
    "prompt",
    "proof",
    "command",
    "checklist",
];
const DATA_SUFFIXES: [&str; 9] = [
    ".csv", ".tsv", ".json", ".jsonl", ".yaml", ".yml", ".txt", ".log", ".md",
];
const COLUMNS_HINT: &str = "add \"columns\": [...] in table order (one data-file column per table column) and name the row identifier with \"key\"";

fn re_id() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^app:[A-Za-z0-9][A-Za-z0-9:._-]*$").unwrap())
}

fn re_label() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\label\s*\{([^}]*)\}").unwrap())
}

fn re_appendix() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\appendix\b").unwrap())
}

fn re_table_begin() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\begin\s*\{table\*?\}").unwrap())
}

fn re_table_end() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\end\s*\{table\*?\}").unwrap())
}

fn re_tabular_begin() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\begin\s*\{(tabular\*?|tabularx|longtable)\}").unwrap())
}

fn re_ref() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"\\(?:ref|eqref|autoref|cref|Cref|vref|pageref|nameref|cpageref|Cpageref|labelcref)\*?\{([^}]*)\}",
        )
        .unwrap()
    })
}

fn re_non_alnum() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[^a-z0-9]+").unwrap())
}

fn re_cmd_simple() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\[A-Za-z]+\*?").unwrap())
}

fn re_prose_strip() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\[A-Za-z]+\*?(?:\[[^\]]*\])?(?:\{[^{}]*\})?").unwrap())
}

fn re_struct_env() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\begin\s*\{(?:table|figure|theorem|lemma|proof)").unwrap())
}

fn re_command_at() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\\([A-Za-z@]+)\*?").unwrap())
}

fn re_command_any() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\([A-Za-z@]+)\*?").unwrap())
}

fn re_spacing_cmd() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\(?:quad|qquad|enspace|thinspace|,|;|:|!)").unwrap())
}

fn re_row_padding() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\s*\[[^\]]*\]").unwrap())
}

fn re_header_rule() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\\(?:midrule|cmidrule(?:\[[^\]]*\])?(?:\([^)]*\))?\{[^}]*\}|cline\{[^}]*\})")
            .unwrap()
    })
}

fn table_rule_regexes() -> &'static Vec<Regex> {
    static RES: OnceLock<Vec<Regex>> = OnceLock::new();
    RES.get_or_init(|| {
        vec![
            Regex::new(r"\\(?:toprule|midrule|bottomrule|hline|addlinespace|endhead|endfirsthead|endfoot|endlastfoot|noalign)\b(?:\[[^\]]*\])?").unwrap(),
            Regex::new(r"\\cmidrule(?:\[[^\]]*\])?(?:\([^)]*\))?\{[^}]*\}").unwrap(),
            Regex::new(r"\\cline\{[^}]*\}").unwrap(),
            Regex::new(r"\\specialrule\{[^}]*\}\{[^}]*\}\{[^}]*\}").unwrap(),
            Regex::new(r"\\rowcolor(?:\[[^\]]*\])?\{[^{}]*\}").unwrap(),
            Regex::new(r"\\cellcolor(?:\[[^\]]*\])?\{[^{}]*\}").unwrap(),
            Regex::new(r"\\arrayrulecolor\{[^{}]*\}").unwrap(),
        ]
    })
}

fn re_md_sep_cell() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^:?-{3,}:?$").unwrap())
}

fn is_wrapper_command(name: &str) -> bool {
    matches!(
        name,
        "multicolumn"
            | "multirow"
            | "makecell"
            | "shortstack"
            | "thead"
            | "text"
            | "textbf"
            | "textit"
            | "emph"
            | "underline"
            | "mathrm"
            | "mathbf"
            | "mathit"
            | "textsc"
            | "texttt"
            | "textrm"
            | "textsf"
            | "num"
            | "textsuperscript"
            | "textsubscript"
    )
}

fn normal(text: &str) -> String {
    re_non_alnum()
        .replace_all(&py_casefold(text), "")
        .into_owned()
}

fn val_str(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

fn inside_root(root: &Path, rel: &str) -> bool {
    if rel.is_empty() || Path::new(rel).is_absolute() {
        return false;
    }
    let Ok(r_root) = std::fs::canonicalize(root) else {
        return false;
    };
    let joined = root.join(rel);
    if let Ok(r_path) = std::fs::canonicalize(&joined) {
        return r_path.starts_with(&r_root);
    }
    // Non-existent target: normalize lexically to check traversal
    let mut cur = r_root.clone();
    for comp in Path::new(rel).components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::Normal(p) => cur.push(p),
            std::path::Component::ParentDir => {
                if !cur.pop() || !cur.starts_with(&r_root) {
                    return false;
                }
            }
            _ => return false,
        }
    }
    cur.starts_with(&r_root)
}

pub fn plan_paths(plan: &Value) -> Vec<String> {
    let Some(sections) = plan.get("sections").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for sec in sections {
        let Some(ev) = sec.get("evidence").and_then(Value::as_array) else {
            continue;
        };
        for entry in ev {
            if let Some(p) = entry.get("path").and_then(Value::as_str) {
                if !p.is_empty() {
                    out.push(p.to_string());
                }
            }
        }
    }
    out
}

fn columns_errors(entry: &Map<String, Value>, kind: Option<&str>, where_: &str) -> Vec<String> {
    let columns = entry.get("columns").filter(|v| !v.is_null());
    let key = entry.get("key").filter(|v| !v.is_null());
    let mut errors = Vec::new();
    if columns.is_none() {
        if let Some(k) = key {
            return vec![format!(
                "{where_}: key {} needs the ordered columns it names",
                py_repr_value(k)
            )];
        }
    }
    let Some(cols_val) = columns else {
        return errors;
    };
    if kind != Some("table") {
        return vec![format!("{where_}: columns only apply to table evidence")];
    }
    let valid_list = cols_val.as_array().filter(|arr| {
        arr.len() >= 2
            && arr
                .iter()
                .all(|c| c.as_str().is_some_and(|s| !s.trim().is_empty()))
    });
    let Some(arr) = valid_list else {
        return vec![format!(
            "{where_}: columns must list the row-key column and at least one value column of the data file, in table order"
        )];
    };
    let names: Vec<String> = arr
        .iter()
        .map(|c| c.as_str().unwrap().trim().to_string())
        .collect();
    let unique: HashSet<&String> = names.iter().collect();
    if unique.len() != names.len() {
        errors.push(format!(
            "{where_}: columns repeats a data column; each table column maps once"
        ));
    }
    if let Some(kv) = key {
        match kv.as_str() {
            Some(ks) if !ks.trim().is_empty() => {
                if !names.iter().any(|n| n == ks.trim()) {
                    errors.push(format!(
                        "{where_}: key {} is not one of the declared columns {}",
                        py_repr_str(ks),
                        py_repr_str_list(&names)
                    ));
                }
            }
            _ => {
                errors.push(format!(
                    "{where_}: key must name one of the declared columns"
                ));
            }
        }
    }
    errors
}

fn evidence_errors(entry: &Value, root: &Path, where_: &str) -> Vec<String> {
    let Some(eo) = entry.as_object() else {
        return vec![format!("{where_}: evidence entries must be objects")];
    };
    let allowed: HashSet<&str> = [
        "kind", "path", "label", "command", "locator", "note", "columns", "key",
    ]
    .into_iter()
    .collect();
    let mut errors = Vec::new();
    let mut unknown: Vec<String> = eo
        .keys()
        .filter(|k| !allowed.contains(k.as_str()))
        .cloned()
        .collect();
    unknown.sort();
    if !unknown.is_empty() {
        errors.push(format!(
            "{where_}: evidence fields {} are not part of the schema",
            py_repr_str_list(&unknown)
        ));
    }
    let kind_val = eo.get("kind");
    let kind = kind_val.and_then(Value::as_str);
    if !kind.is_some_and(|k| EVIDENCE_KINDS.contains(&k)) {
        let ek: Vec<String> = EVIDENCE_KINDS.iter().map(|s| s.to_string()).collect();
        let kv_repr = kind_val
            .map(py_repr_value)
            .unwrap_or_else(|| "None".to_string());
        errors.push(format!(
            "{where_}: evidence kind {kv_repr} must be one of {}",
            py_repr_str_list(&ek)
        ));
    }
    let path = val_str(eo.get("path"));
    if path.is_empty() {
        errors.push(format!("{where_}: evidence needs a path"));
    } else if !inside_root(root, &path) {
        errors.push(format!(
            "{where_}: evidence path {} escapes the paper directory",
            py_repr_str(&path)
        ));
    } else if !root.join(&path).is_file() {
        errors.push(format!(
            "{where_}: evidence path {} does not exist",
            py_repr_str(&path)
        ));
    }
    let label = val_str(eo.get("label"));
    if matches!(kind, Some("table" | "figure" | "proof")) && label.is_empty() {
        errors.push(format!(
            "{where_}: {} evidence needs the label it proves",
            kind.unwrap()
        ));
    }
    if kind == Some("table") {
        if !label.is_empty() && !label.starts_with("tab:") {
            errors.push(format!(
                "{where_}: table label {} must start with tab:",
                py_repr_str(&label)
            ));
        }
        let suffix = Path::new(&path)
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| format!(".{}", e.to_lowercase()))
            .unwrap_or_default();
        if !path.is_empty() && !DATA_SUFFIXES.contains(&suffix.as_str()) {
            errors.push(format!(
                "{where_}: a table must name its data file ({}), not the .tex that renders it; that would check the table against itself",
                DATA_SUFFIXES.join("/")
            ));
        }
    }
    if kind == Some("figure") && !label.is_empty() && !label.starts_with("fig:") {
        errors.push(format!(
            "{where_}: figure label {} must start with fig:",
            py_repr_str(&label)
        ));
    }
    if kind == Some("command") && val_str(eo.get("command")).trim().is_empty() {
        errors.push(format!(
            "{where_}: command evidence records the command it ran"
        ));
    }
    errors.extend(columns_errors(eo, kind, where_));
    errors
}

pub fn plan_errors(plan: &Value, paper_dir: &Path) -> Vec<String> {
    let Some(po) = plan.as_object() else {
        return vec![format!("{PLAN_FILE} must be a JSON object")];
    };
    let mut errors = Vec::new();
    let allowed_top: HashSet<&str> = ["schema", "sections", "absent_reason"]
        .into_iter()
        .collect();
    let mut unknown: Vec<String> = po
        .keys()
        .filter(|k| !allowed_top.contains(k.as_str()))
        .cloned()
        .collect();
    unknown.sort();
    if !unknown.is_empty() {
        errors.push(format!(
            "{PLAN_FILE} fields {} are not part of the schema",
            py_repr_str_list(&unknown)
        ));
    }
    if po.get("schema").and_then(Value::as_str) != Some(SCHEMA) {
        errors.push(format!(
            "{PLAN_FILE} schema must be {}",
            py_repr_str(SCHEMA)
        ));
    }
    let Some(sections) = po.get("sections").and_then(Value::as_array) else {
        errors.push(format!("{PLAN_FILE} \"sections\" must be a list"));
        return errors;
    };
    let absent_reason = val_str(po.get("absent_reason"));
    if sections.is_empty() {
        if absent_reason.trim().is_empty() {
            errors.push(format!(
                "{PLAN_FILE} has no sections and no absent_reason; say why the paper has no appendix"
            ));
        }
        return errors;
    }
    if !absent_reason.is_empty() {
        errors.push(format!(
            "{PLAN_FILE} has sections and an absent_reason; they contradict"
        ));
    }
    let allowed_sec: HashSet<&str> = ["id", "title", "kind", "evidence", "not_measured", "note"]
        .into_iter()
        .collect();
    let mut ids: Vec<String> = Vec::new();
    for (index, section) in sections.iter().enumerate() {
        let where_ = format!("{PLAN_FILE} section {index}");
        let Some(so) = section.as_object() else {
            errors.push(format!("{where_} must be an object"));
            continue;
        };
        let mut s_unk: Vec<String> = so
            .keys()
            .filter(|k| !allowed_sec.contains(k.as_str()))
            .cloned()
            .collect();
        s_unk.sort();
        if !s_unk.is_empty() {
            errors.push(format!(
                "{where_}: fields {} are not part of the schema",
                py_repr_str_list(&s_unk)
            ));
        }
        let sid = val_str(so.get("id"));
        if !re_id().is_match(&sid) {
            errors.push(format!(
                "{where_}: id {} must match ^app:[A-Za-z0-9][A-Za-z0-9:._-]*$",
                py_repr_str(&sid)
            ));
        }
        ids.push(sid);
        if val_str(so.get("title")).trim().is_empty() {
            errors.push(format!("{where_}: every section needs its title"));
        }
        if let Some(kv) = so
            .get("kind")
            .filter(|v| !v.is_null() && v.as_str() != Some(""))
        {
            let k_ok = kv.as_str().is_some_and(|k| SECTION_KINDS.contains(&k));
            if !k_ok {
                let sk: Vec<String> = SECTION_KINDS.iter().map(|s| s.to_string()).collect();
                errors.push(format!(
                    "{where_}: kind {} must be one of {}",
                    py_repr_value(kv),
                    py_repr_str_list(&sk)
                ));
            }
        }
        let ev_val = so.get("evidence");
        let evidence = match ev_val {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(a)) => a.clone(),
            Some(_) => {
                errors.push(format!("{where_}: evidence must be a list"));
                continue;
            }
        };
        let reason = val_str(so.get("not_measured")).trim().to_string();
        if evidence.is_empty() && reason.is_empty() {
            errors.push(format!(
                "{where_}: every appendix section needs a checkable artifact or an explicit not_measured reason"
            ));
        }
        for entry in &evidence {
            errors.extend(evidence_errors(entry, paper_dir, &where_));
        }
    }
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for id in &ids {
        *counts.entry(id.as_str()).or_insert(0) += 1;
    }
    let mut dups: Vec<String> = counts
        .into_iter()
        .filter(|(_, c)| *c > 1)
        .map(|(k, _)| k.to_string())
        .collect();
    dups.sort();
    if !dups.is_empty() {
        errors.push(format!(
            "{PLAN_FILE} repeats section ids {}",
            py_repr_str_list(&dups)
        ));
    }
    errors
}

fn clean_title(raw: &str) -> String {
    re_cmd_simple()
        .replace_all(raw, " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn appendix_sections(source: &str) -> Vec<Value> {
    let Some(app_match) = re_appendix().find(source) else {
        return Vec::new();
    };
    let start = app_match.end();
    // Compute byte offset of each 1-based line
    let mut offsets: Vec<usize> = vec![0];
    let bytes = source.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'\n' {
            offsets.push(i + 1);
        }
    }
    offsets.push(source.len());

    let headings: Vec<(i64, String, String)> = iter_section_headings(source)
        .into_iter()
        .filter(|(line, cmd, _)| {
            cmd == "section"
                && offsets
                    .get((*line - 1).max(0) as usize)
                    .copied()
                    .unwrap_or(0)
                    >= start
        })
        .collect();
    let mut sections = Vec::new();
    for (idx, (line, _, raw_title)) in headings.iter().enumerate() {
        let begin = offsets[(*line - 1) as usize];
        let end = if idx + 1 < headings.len() {
            offsets[(headings[idx + 1].0 - 1) as usize]
        } else {
            source.len()
        };
        let body = &source[begin..end];
        let labels: Vec<String> = re_label()
            .captures_iter(body)
            .map(|c| c[1].to_string())
            .collect();
        let app_labels: Vec<&String> = labels.iter().filter(|l| l.starts_with("app:")).collect();
        let title = clean_title(raw_title);
        let prose_s = re_prose_strip().replace_all(body, " ");
        let prose_clean = prose_s.replace(['{', '}', '\\'], " ");
        if app_labels.is_empty() && prose_clean.trim().is_empty() && !re_struct_env().is_match(body)
        {
            continue;
        }
        let primary_label = app_labels.first().map(|s| s.as_str()).unwrap_or("");
        sections.push(json!({
            "title": title,
            "label": primary_label,
            "labels": labels,
            "text": body,
        }));
    }
    sections
}

fn body_refs(text: &str) -> HashSet<String> {
    let mut out = HashSet::new();
    for caps in re_ref().captures_iter(text) {
        for label in caps[1].split(',') {
            let l = label.trim();
            if !l.is_empty() {
                out.insert(l.to_string());
            }
        }
    }
    out
}

fn table_block(text: &str, label: &str) -> Option<String> {
    let label_re = Regex::new(&format!(r"\\label\s*\{{\s*{}\s*\}}", regex::escape(label))).ok()?;
    for m in re_table_begin().find_iter(text) {
        let Some(end) = re_table_end().find(&text[m.end()..]) else {
            continue;
        };
        let block = &text[m.start()..m.end() + end.end()];
        if label_re.is_match(block) {
            return Some(block.to_string());
        }
    }
    None
}

fn tabular_body(block: &str) -> String {
    let Some(caps) = re_tabular_begin().captures(block) else {
        return String::new();
    };
    let full = caps.get(0).unwrap();
    let env = &caps[1];
    let end_re = Regex::new(&format!(r"\\end\s*\{{{}\}}", regex::escape(env))).unwrap();
    let Some(end) = end_re.find(&block[full.end()..]) else {
        return String::new();
    };
    let stop = full.end() + end.start();
    let mut pos = full.end();
    let mut groups = 0usize;
    let wanted = if env == "tabular*" || env == "tabularx" {
        2
    } else {
        1
    };
    let bytes = block.as_bytes();
    while groups < wanted && pos < stop {
        while pos < stop && bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if pos < stop && bytes[pos] == b'[' {
            pos = block[pos..stop]
                .find(']')
                .map(|rel| pos + rel + 1)
                .unwrap_or(stop);
        } else if pos < stop && bytes[pos] == b'{' {
            pos = group_end_bytes(block, pos, b'{', b'}').unwrap_or(block.len());
            groups += 1;
        } else {
            break;
        }
    }
    block[pos.min(stop)..stop].to_string()
}

fn split_top_level(text: &str, sep: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut depth = 0usize;
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if depth == 0 && text[i..].starts_with(sep) {
            parts.push(text[start..i].to_string());
            i += sep.len();
            start = i;
            continue;
        }
        let b = bytes[i];
        if b == b'\\' && i + 1 < bytes.len() {
            let next_len = text[i + 1..]
                .chars()
                .next()
                .map(char::len_utf8)
                .unwrap_or(1);
            i += 1 + next_len;
            continue;
        }
        if b == b'{' {
            depth += 1;
        } else if b == b'}' {
            depth = depth.saturating_sub(1);
        }
        i += 1;
    }
    parts.push(text[start..].to_string());
    parts
}

fn rewrite_wrappers(input: &str) -> String {
    let mut text = input.to_string();
    for _ in 0..4 {
        let mut out = String::with_capacity(text.len());
        let mut idx = 0usize;
        let mut changed = false;
        while idx < text.len() {
            let m = re_command_at().captures(&text[idx..]);
            let is_wrap = m.as_ref().is_some_and(|c| is_wrapper_command(&c[1]));
            if !is_wrap {
                let ch = text[idx..].chars().next().unwrap();
                out.push(ch);
                idx += ch.len_utf8();
                continue;
            }
            let full_end = idx + m.unwrap().get(0).unwrap().end();
            let mut cursor = full_end;
            let mut args: Vec<String> = Vec::new();
            let bytes = text.as_bytes();
            loop {
                while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                    cursor += 1;
                }
                if cursor < bytes.len() && bytes[cursor] == b'[' {
                    let Some(end) = group_end_bytes(&text, cursor, b'[', b']') else {
                        break;
                    };
                    cursor = end;
                } else if cursor < bytes.len() && bytes[cursor] == b'{' {
                    let Some(end) = group_end_bytes(&text, cursor, b'{', b'}') else {
                        break;
                    };
                    args.push(text[cursor + 1..end - 1].to_string());
                    cursor = end;
                } else {
                    break;
                }
            }
            if args.is_empty() {
                out.push_str(&text[idx..full_end]);
                idx = full_end;
            } else {
                out.push_str(args.last().unwrap());
                idx = cursor;
                changed = true;
            }
        }
        text = out;
        if !changed {
            break;
        }
    }
    text
}

fn cell_text(cell: &str) -> String {
    let text = rewrite_wrappers(cell);
    let text = re_spacing_cmd().replace_all(&text, " ");
    let text = re_command_any().replace_all(&text, " ");
    let text = text.replace(r"\\", " ").replace(['$', '{', '}'], " ");
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn key_matches(cell: &str, value: &str) -> bool {
    let left = cell_text(cell);
    let right = value.trim();
    if normal(&left) == normal(right) {
        return true;
    }
    match (
        ExactDecimal::parse_token(&left),
        ExactDecimal::parse_token(right),
    ) {
        (Some(lv), Some(rv)) => lv == rv,
        _ => false,
    }
}

fn table_rows(body: &str) -> Vec<Vec<String>> {
    let text = strip_latex_comments(body);
    let mut rows = Vec::new();
    for raw_row in split_top_level(&text, r"\\") {
        let mut raw = re_row_padding().replace(&raw_row, " ").into_owned();
        for pat in table_rule_regexes() {
            raw = pat.replace_all(&raw, " ").into_owned();
        }
        if raw.trim().is_empty() {
            continue;
        }
        let mut cells: Vec<String> = Vec::new();
        for raw_cell in split_top_level(&raw, "&") {
            let mut c = raw_cell;
            for pat in table_rule_regexes() {
                c = pat.replace_all(&c, " ").into_owned();
            }
            cells.push(c.trim().to_string());
        }
        while cells.last().is_some_and(|c| c.is_empty()) {
            cells.pop();
        }
        if cells.iter().any(|c| !c.is_empty()) {
            rows.push(cells);
        }
    }
    rows
}

fn header_row_count(body: &str) -> usize {
    let text = strip_latex_comments(body);
    for m in re_header_rule().find_iter(&text) {
        let count = split_top_level(&text[..m.start()], r"\\")
            .len()
            .saturating_sub(1);
        if count > 0 {
            return count;
        }
    }
    0
}

fn text_cell(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::Bool(true) => "true".to_string(),
        Value::Bool(false) => "false".to_string(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

type ParsedDataRows = (Vec<String>, Vec<HashMap<String, String>>);

fn records_from_value(value: &Value, filename: &str) -> Result<ParsedDataRows, String> {
    if let Some(arr) = value.as_array() {
        if !arr.is_empty() && arr.iter().all(Value::is_object) {
            let header: Vec<String> = arr[0].as_object().unwrap().keys().cloned().collect();
            let rows = arr
                .iter()
                .map(|r| {
                    let ro = r.as_object().unwrap();
                    header
                        .iter()
                        .map(|k| (k.clone(), ro.get(k).map(text_cell).unwrap_or_default()))
                        .collect()
                })
                .collect();
            return Ok((header, rows));
        }
        if !arr.is_empty() && arr.iter().all(Value::is_array) {
            let header: Vec<String> = arr[0]
                .as_array()
                .unwrap()
                .iter()
                .map(|c| text_cell(c).trim().to_string())
                .collect();
            let rows = arr[1..]
                .iter()
                .map(|r| {
                    let ra = r.as_array().unwrap();
                    header
                        .iter()
                        .enumerate()
                        .map(|(i, k)| {
                            let cell = ra
                                .get(i)
                                .map(|v| text_cell(v).trim().to_string())
                                .unwrap_or_default();
                            (k.clone(), cell)
                        })
                        .collect()
                })
                .collect();
            return Ok((header, rows));
        }
    }
    if let Some(obj) = value.as_object() {
        if obj.values().all(|v| !v.is_object() && !v.is_array()) {
            let header: Vec<String> = obj.keys().cloned().collect();
            let row: HashMap<String, String> =
                obj.iter().map(|(k, v)| (k.clone(), text_cell(v))).collect();
            return Ok((header, vec![row]));
        }
    }
    Err(format!(
        "{filename} is not a columnar data file: use a list of objects, a list of rows with a header row, or an object of scalar fields"
    ))
}

/// RFC4180-compatible CSV parser for a single-byte delimiter.
fn parse_csv_rows(text: &str, delim: char) -> Vec<Vec<String>> {
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut row: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut in_quotes = false;
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if in_quotes {
            if ch == '"' {
                if i + 1 < chars.len() && chars[i + 1] == '"' {
                    field.push('"');
                    i += 2;
                    continue;
                }
                in_quotes = false;
            } else {
                field.push(ch);
            }
        } else if ch == '"' && field.is_empty() {
            in_quotes = true;
        } else if ch == delim {
            row.push(field.trim().to_string());
            field.clear();
        } else if ch == '\r' || ch == '\n' {
            if ch == '\r' && i + 1 < chars.len() && chars[i + 1] == '\n' {
                i += 1;
            }
            row.push(field.trim().to_string());
            field.clear();
            if row.iter().any(|c| !c.is_empty()) {
                rows.push(std::mem::take(&mut row));
            } else {
                row.clear();
            }
        } else {
            field.push(ch);
        }
        i += 1;
    }
    if !field.is_empty() || !row.is_empty() {
        row.push(field.trim().to_string());
        if row.iter().any(|c| !c.is_empty()) {
            rows.push(row);
        }
    }
    rows
}

fn sniff_delimiter(text: &str) -> Option<char> {
    let lines: Vec<&str> = text
        .lines()
        .take(20)
        .filter(|l| !l.trim().is_empty())
        .collect();
    if lines.is_empty() {
        return None;
    }
    let mut best: Option<(char, usize, usize)> = None;
    for delim in ['|', '\t', ',', ';'] {
        let counts: Vec<usize> = lines
            .iter()
            .map(|l| {
                parse_csv_rows(l, delim)
                    .first()
                    .map(|r| r.len())
                    .unwrap_or(0)
            })
            .collect();
        let positive = counts.iter().filter(|&&c| c >= 2).count();
        if positive == 0 {
            continue;
        }
        // Frequency of most common column count >= 2
        let mut freq: HashMap<usize, usize> = HashMap::new();
        for &c in &counts {
            if c >= 2 {
                *freq.entry(c).or_insert(0) += 1;
            }
        }
        let max_freq = freq.values().copied().max().unwrap_or(0);
        let score = (max_freq, positive);
        if best.is_none_or(|(_, bf, bp)| score > (bf, bp)) {
            best = Some((delim, score.0, score.1));
        }
    }
    best.map(|(d, _, _)| d)
}

fn delimited_rows(text: &str, delim: Option<char>) -> Vec<Vec<String>> {
    let Some(d) = delim else {
        return text
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| vec![l.trim().to_string()])
            .collect();
    };
    let mut rows = parse_csv_rows(text, d);
    if d == '|' {
        for r in &mut rows {
            if r.len() >= 2
                && r.first().is_some_and(String::is_empty)
                && r.last().is_some_and(String::is_empty)
            {
                r.remove(0);
                r.pop();
            }
        }
    }
    rows.into_iter()
        .filter(|r| {
            let non_empty: Vec<&String> = r.iter().filter(|c| !c.is_empty()).collect();
            !(!non_empty.is_empty() && non_empty.iter().all(|c| re_md_sep_cell().is_match(c)))
        })
        .collect()
}

fn read_data_rows(path: &Path) -> Result<ParsedDataRows, String> {
    let filename = path.file_name().and_then(|n| n.to_str()).unwrap_or("data");
    let raw_bytes = std::fs::read(path).map_err(|e| format!("cannot read {filename}: {e}"))?;
    let raw_str = String::from_utf8_lossy(&raw_bytes);
    let text = raw_str.strip_prefix('\u{feff}').unwrap_or(&raw_str);
    let suffix = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| format!(".{}", e.to_lowercase()))
        .unwrap_or_default();

    if suffix == ".json" {
        let val: Value =
            serde_json::from_str(text).map_err(|e| format!("{filename} is not valid JSON: {e}"))?;
        return records_from_value(&val, filename);
    }
    if suffix == ".jsonl" {
        let mut records: Vec<Value> = Vec::new();
        for (idx, line) in text.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            let num = idx + 1;
            let rec: Value = serde_json::from_str(line)
                .map_err(|e| format!("{filename}:{num} is not valid JSON: {e}"))?;
            if !rec.is_object() {
                return Err(format!("{filename}:{num} is not a JSON object"));
            }
            records.push(rec);
        }
        if records.is_empty() {
            return Err(format!("{filename} has no records"));
        }
        return records_from_value(&Value::Array(records), filename);
    }
    if suffix == ".yaml" || suffix == ".yml" {
        let yaml_val: serde_yaml::Value =
            serde_yaml::from_str(text).map_err(|e| format!("{filename} is not valid YAML: {e}"))?;
        let json_val: Value = serde_json::to_value(yaml_val)
            .map_err(|e| format!("{filename} is not valid YAML: {e}"))?;
        return records_from_value(&json_val, filename);
    }

    let delim = match suffix.as_str() {
        ".csv" => Some(','),
        ".tsv" => Some('\t'),
        _ => sniff_delimiter(text),
    };
    let rows = delimited_rows(text, delim);
    if rows.is_empty() {
        return Err(format!("{filename} has no rows"));
    }
    let header: Vec<String> = rows[0].iter().map(|c| c.trim().to_string()).collect();
    let uniq: HashSet<&String> = header.iter().collect();
    if header.iter().any(String::is_empty) || uniq.len() != header.len() {
        return Err(format!(
            "{filename} needs a header row with distinct, non-empty column names"
        ));
    }
    let data = rows[1..]
        .iter()
        .map(|row| {
            header
                .iter()
                .enumerate()
                .map(|(i, k)| (k.clone(), row.get(i).cloned().unwrap_or_default()))
                .collect()
        })
        .collect();
    Ok((header, data))
}

fn table_columns(
    entry: &Value,
    rows: &[Vec<String>],
    header: &[String],
    path: &str,
    where_: &str,
    label: &str,
) -> Result<(Vec<String>, String), String> {
    let declared = entry.get("columns").filter(|v| !v.is_null());
    let Some(decl) = declared else {
        let first = &rows[0];
        let first_norm: Vec<String> = first.iter().map(|c| normal(&cell_text(c))).collect();
        let hdr_norm: Vec<String> = header.iter().map(|h| normal(h)).collect();
        if first.len() != header.len() || first_norm != hdr_norm {
            return Err(format!(
                "{where_}: table {} does not declare its data columns and its first row {} does not name the columns of {path} ({}); {COLUMNS_HINT}",
                py_repr_str(label),
                py_repr_str_list(first),
                py_repr_str_list(header)
            ));
        }
        return Ok((header.to_vec(), header[0].clone()));
    };
    let columns: Vec<String> = decl
        .as_array()
        .map(|a| {
            a.iter()
                .map(|c| val_str(Some(c)).trim().to_string())
                .collect()
        })
        .unwrap_or_default();
    if columns.len() < 2 {
        return Err(format!(
            "{where_}: table {} needs a row-key column and at least one value column in \"columns\"",
            py_repr_str(label)
        ));
    }
    let key = entry
        .get("key")
        .filter(|v| !v.is_null() && v.as_str() != Some(""))
        .map(|v| val_str(Some(v)).trim().to_string())
        .unwrap_or_else(|| columns[0].clone());
    let missing: Vec<String> = columns
        .iter()
        .filter(|c| !header.contains(c))
        .cloned()
        .collect();
    if !missing.is_empty() {
        return Err(format!(
            "{where_}: table {} maps to data columns {}, which {path} does not have (columns: {})",
            py_repr_str(label),
            py_repr_str_list(&missing),
            py_repr_str_list(header)
        ));
    }
    if !columns.contains(&key) {
        return Err(format!(
            "{where_}: table {} key {} is not one of its columns {}",
            py_repr_str(label),
            py_repr_str(&key),
            py_repr_str_list(&columns)
        ));
    }
    Ok((columns, key))
}

#[allow(clippy::too_many_arguments)]
fn is_header_row(
    row: &[String],
    index: usize,
    columns: &[String],
    header: &[String],
    key_index: usize,
    key: &str,
    data_rows: &[HashMap<String, String>],
    header_limit: usize,
) -> bool {
    let norms: Vec<String> = row.iter().map(|c| normal(&cell_text(c))).collect();
    let col_norms: Vec<String> = columns.iter().map(|c| normal(c)).collect();
    if norms == col_norms {
        return true;
    }
    let hdr_norms: Vec<String> = header.iter().map(|h| normal(h)).collect();
    if norms == hdr_norms {
        return true;
    }
    if index < header_limit {
        let key_cell = row.get(key_index).map(String::as_str).unwrap_or("");
        return !data_rows
            .iter()
            .any(|rec| key_matches(key_cell, rec.get(key).map(String::as_str).unwrap_or("")));
    }
    false
}

fn table_errors(section: &Value, entry: &Value, root: &Path) -> Vec<String> {
    let label = val_str(entry.get("label"));
    let sec_label = section.get("label").and_then(Value::as_str).unwrap_or("");
    let sec_text = section.get("text").and_then(Value::as_str).unwrap_or("");
    let where_ = format!("appendix section {sec_label}");

    let Some(block) = table_block(sec_text, &label) else {
        return vec![format!(
            "{where_}: table {} is not in that section",
            py_repr_str(&label)
        )];
    };
    let body = tabular_body(&block);
    if body.trim().is_empty() {
        return vec![format!(
            "{where_}: table {} has no tabular source; declare the artifact as a figure or provide the table source",
            py_repr_str(&label)
        )];
    }
    let path = val_str(entry.get("path"));
    let rows = table_rows(&body);
    if rows.is_empty() {
        return vec![format!(
            "{where_}: table {} has no rows to check",
            py_repr_str(&label)
        )];
    }
    let (header, data_rows) = match read_data_rows(&root.join(&path)) {
        Ok(v) => v,
        Err(msg) => return vec![format!("{where_}: table {}: {msg}", py_repr_str(&label))],
    };
    let (columns, key) = match table_columns(entry, &rows, &header, &path, &where_, &label) {
        Ok(v) => v,
        Err(msg) => return vec![msg],
    };
    let key_index = columns.iter().position(|c| c == &key).unwrap();
    let header_limit = header_row_count(&body);
    let empty_pool = SourcePool::new(&Map::new(), &[]);

    let mut errors = Vec::new();
    let mut checked: u64 = 0;

    for (index, row) in rows.iter().enumerate() {
        if is_header_row(
            row,
            index,
            &columns,
            &header,
            key_index,
            &key,
            &data_rows,
            header_limit,
        ) {
            continue;
        }
        if row.len() != columns.len() {
            errors.push(format!(
                "{where_}: table {} row {} has {} cells but columns declares {}",
                py_repr_str(&label),
                py_repr_str(&cell_text(&row[0])),
                row.len(),
                columns.len()
            ));
            continue;
        }
        for (col_idx, cell) in row.iter().enumerate() {
            if col_idx == key_index {
                continue;
            }
            let mut out_m = Map::new();
            out_m.insert("cell".into(), Value::String(cell.clone()));
            let rep = check_with_pool(&out_m, &empty_pool, true);
            checked += rep
                .pointer("/checked/numbers")
                .and_then(Value::as_u64)
                .unwrap_or(0);
        }
        let key_cell = &row[key_index];
        let key_text = cell_text(key_cell);
        let candidates: Vec<&HashMap<String, String>> = data_rows
            .iter()
            .filter(|rec| key_matches(key_cell, rec.get(&key).map(String::as_str).unwrap_or("")))
            .collect();
        if candidates.is_empty() {
            errors.push(format!(
                "{where_}: table {} row {} is not in {path}: column {} has no such value",
                py_repr_str(&label),
                py_repr_str(&key_text),
                py_repr_str(&key)
            ));
            continue;
        }
        let mut row_errors: Vec<String> = Vec::new();
        for record in candidates {
            let mut cand_errors: Vec<String> = Vec::new();
            for (col_idx, cell) in row.iter().enumerate() {
                if col_idx == key_index {
                    continue;
                }
                let mapped = record
                    .get(&columns[col_idx])
                    .map(String::as_str)
                    .unwrap_or("");
                let mut src_m = Map::new();
                src_m.insert("data".into(), Value::String(mapped.to_string()));
                let pool = SourcePool::new(&src_m, &[]);
                let mut out_m = Map::new();
                out_m.insert(format!("cell {}", col_idx + 1), Value::String(cell.clone()));
                let report = check_with_pool(&out_m, &pool, true);
                let unsourced: Vec<String> = report
                    .get("unsourced")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter(|item| {
                                item.get("kind").and_then(Value::as_str) == Some("number")
                            })
                            .filter_map(|item| item.get("value").and_then(Value::as_str))
                            .map(py_repr_str)
                            .collect()
                    })
                    .unwrap_or_default();
                if !unsourced.is_empty() {
                    cand_errors.push(format!(
                        "{where_}: table {} row {} column {} ({}) states {}, but {path} row {} has {} in column {}",
                        py_repr_str(&label),
                        py_repr_str(&key_text),
                        col_idx + 1,
                        py_repr_str(&columns[col_idx]),
                        unsourced.join(", "),
                        py_repr_str(&key_text),
                        py_repr_str(mapped),
                        py_repr_str(&columns[col_idx]),
                    ));
                }
            }
            if cand_errors.is_empty() {
                row_errors.clear();
                break;
            }
            row_errors = cand_errors;
        }
        errors.extend(row_errors);
    }

    if !errors.is_empty() {
        return errors;
    }
    if checked == 0 {
        return vec![format!(
            "{where_}: table {} has no numeric cell to trace; declare a prompt/hyperparameter/data artifact instead",
            py_repr_str(&label)
        )];
    }
    Vec::new()
}

pub fn audit(source: &str, plan: Option<&Value>, paper_dir: &Path) -> Value {
    let sections = appendix_sections(source);
    let mut rows: Vec<Value> = Vec::new();
    let mut failures: Vec<String> = Vec::new();

    let mut add_row = |check_name: &str, ok: bool, detail: String, section: &str| {
        rows.push(json!({
            "check": check_name,
            "ok": ok,
            "detail": detail,
            "section": section,
        }));
        if !ok {
            failures.push(detail);
        }
    };

    let Some(plan_val) = plan.filter(|v| !v.is_null()) else {
        if !sections.is_empty() {
            add_row(
                "paper.appendix-evidence",
                false,
                format!(
                    "the paper has {} appendix section(s) but no {PLAN_FILE}; declare each section's checkable artifacts (or its NOT-MEASURED reason)",
                    sections.len()
                ),
                "",
            );
        } else {
            add_row(
                "paper.appendix-evidence",
                true,
                "no appendix and no plan".to_string(),
                "",
            );
        }
        return json!({
            "present": !sections.is_empty(),
            "sections": [],
            "rows": rows,
            "failures": failures,
        });
    };

    if let Some(err) = plan_val
        .get("_error")
        .filter(|v| !v.is_null() && v.as_str() != Some(""))
    {
        add_row("paper.appendix-evidence", false, val_str(Some(err)), "");
        return json!({
            "present": !sections.is_empty(),
            "sections": [],
            "rows": rows,
            "failures": failures,
        });
    }

    let schema_errors = plan_errors(plan_val, paper_dir);
    if !schema_errors.is_empty() {
        for err in schema_errors {
            add_row("paper.appendix-evidence", false, err, "");
        }
        return json!({
            "present": !sections.is_empty(),
            "sections": [],
            "rows": rows,
            "failures": failures,
        });
    }

    let planned = plan_val
        .get("sections")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if sections.is_empty() {
        if !planned.is_empty() {
            add_row(
                "paper.appendix-evidence",
                false,
                format!(
                    "{PLAN_FILE} declares {} appendix section(s) but the expanded source has no \\appendix",
                    planned.len()
                ),
                "",
            );
        } else {
            let abs_r = val_str(plan_val.get("absent_reason"));
            add_row(
                "paper.appendix-evidence",
                true,
                format!("no appendix; absent_reason: {abs_r}"),
                "",
            );
        }
        return json!({
            "present": false,
            "sections": [],
            "rows": rows,
            "failures": failures,
        });
    }

    let appendix_at = re_appendix().find(source).map(|m| m.start()).unwrap_or(0);
    let brefs = body_refs(&source[..appendix_at]);
    let mut by_label: HashMap<String, usize> = HashMap::new();
    let mut by_title: HashMap<String, usize> = HashMap::new();
    for (idx, sec) in sections.iter().enumerate() {
        let lbl = sec.get("label").and_then(Value::as_str).unwrap_or("");
        if !lbl.is_empty() {
            by_label.insert(lbl.to_string(), idx);
        }
        let ttl = sec.get("title").and_then(Value::as_str).unwrap_or("");
        by_title.insert(normal(ttl), idx);
    }

    let mut matched: HashSet<usize> = HashSet::new();
    let mut recorded: Vec<Value> = Vec::new();
    for entry in &planned {
        let eid = entry.get("id").and_then(Value::as_str).unwrap_or("");
        let etitle = entry.get("title").and_then(Value::as_str).unwrap_or("");
        let sec_idx = by_label
            .get(eid)
            .copied()
            .or_else(|| by_title.get(&normal(etitle)).copied());
        let Some(sidx) = sec_idx else {
            let t_repr = entry
                .get("title")
                .map(py_repr_value)
                .unwrap_or_else(|| "None".to_string());
            add_row(
                "paper.appendix-evidence",
                false,
                format!(
                    "planned appendix section {} ({t_repr}) is not in the expanded source",
                    py_repr_str(eid)
                ),
                "",
            );
            continue;
        };
        matched.insert(sidx);
        let section = &sections[sidx];
        let sec_label = section.get("label").and_then(Value::as_str).unwrap_or("");
        let sec_title = section.get("title").and_then(Value::as_str).unwrap_or("");
        let sec_text = section.get("text").and_then(Value::as_str).unwrap_or("");
        let where_ = if !sec_label.is_empty() {
            sec_label
        } else {
            sec_title
        };
        if sec_label.is_empty() {
            add_row(
                "paper.appendix-evidence",
                false,
                format!(
                    "appendix section {} has no \\label{{app:...}}; the body cannot reference it and the plan cannot name it",
                    py_repr_str(where_)
                ),
                where_,
            );
        } else if sec_label != eid {
            add_row(
                "paper.appendix-evidence",
                false,
                format!(
                    "appendix section {} matches planned id {} only by title; use the same \\label",
                    py_repr_str(sec_label),
                    py_repr_str(eid)
                ),
                where_,
            );
        }
        if !brefs.contains(eid) {
            add_row(
                "paper.appendix-referenced",
                false,
                format!(
                    "appendix section {} is never referenced from the body; an unreferenced appendix is padding",
                    py_repr_str(eid)
                ),
                where_,
            );
        } else {
            add_row(
                "paper.appendix-referenced",
                true,
                format!("{eid} is referenced from the body"),
                where_,
            );
        }
        let evidence = entry
            .get("evidence")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let reason = val_str(entry.get("not_measured")).trim().to_string();
        if evidence.is_empty() && !reason.is_empty() {
            if !sec_text.contains(NOT_MEASURED) {
                add_row(
                    "paper.appendix-not-measured",
                    false,
                    format!(
                        "appendix section {} declares \"{reason}\" but the section does not print {NOT_MEASURED}; a reader cannot see the gap",
                        py_repr_str(where_)
                    ),
                    where_,
                );
            } else {
                add_row(
                    "paper.appendix-not-measured",
                    true,
                    format!("{where_}: {NOT_MEASURED} with a reason"),
                    where_,
                );
            }
        }
        for ev_entry in &evidence {
            if ev_entry.get("kind").and_then(Value::as_str) == Some("table") {
                let errs = table_errors(section, ev_entry, paper_dir);
                if errs.is_empty() {
                    let lbl = ev_entry.get("label").and_then(Value::as_str).unwrap_or("");
                    let pth = ev_entry.get("path").and_then(Value::as_str).unwrap_or("");
                    add_row(
                        "paper.appendix-table-source",
                        true,
                        format!("{where_}: table {lbl} matches {pth} column by column"),
                        where_,
                    );
                } else {
                    for err in errs {
                        add_row("paper.appendix-table-source", false, err, where_);
                    }
                }
            } else {
                let k = ev_entry.get("kind").and_then(Value::as_str).unwrap_or("");
                let p = ev_entry.get("path").and_then(Value::as_str).unwrap_or("");
                add_row(
                    "paper.appendix-evidence",
                    true,
                    format!("{where_}: {k} {p}"),
                    where_,
                );
            }
        }
        recorded.push(json!({
            "id": eid,
            "title": entry.get("title").cloned().unwrap_or(Value::Null),
            "kind": entry.get("kind").cloned().unwrap_or(Value::Null),
            "evidence": evidence.len(),
            "not_measured": !reason.is_empty(),
        }));
    }

    for (idx, sec) in sections.iter().enumerate() {
        if !matched.contains(&idx) {
            let lbl = sec.get("label").and_then(Value::as_str).unwrap_or("");
            let ttl = sec.get("title").and_then(Value::as_str).unwrap_or("");
            let name = if !lbl.is_empty() { lbl } else { ttl };
            add_row(
                "paper.appendix-evidence",
                false,
                format!(
                    "appendix section {} is not planned in {PLAN_FILE}; every appendix section declares its evidence",
                    py_repr_str(name)
                ),
                name,
            );
        }
    }

    json!({
        "present": true,
        "sections": recorded,
        "rows": rows,
        "failures": failures,
    })
}
