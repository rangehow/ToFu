//! Existing LaTeX drafts: expand, macros, sections, figures, edits, body-end
//! marking, and unified patch generation (ports `lib/longform/documents/existing_draft.py`).

use crate::error::{ResearchError, ResearchResult};
use crate::longform::latex_scan::{py_casefold, strip_latex_comments};
use fancy_regex::Regex as FancyRegex;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

const BRACED_PAT: &str = r"\{((?:[^{}]|\{(?:[^{}]|\{[^{}]*\})*\})*)\}";

fn re_input() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\(?:input|include)\s*\{([^}]+)\}").unwrap())
}

fn re_newcommand() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        let pat = format!(
            r"\\(?:newcommand|renewcommand|providecommand|DeclareRobustCommand)\*?\s*(?:\{{\s*\\([A-Za-z@]+)\s*\}}|\\([A-Za-z@]+))\s*(?:\[(\d)\])?\s*(\[[^\]]*\])?\s*{BRACED_PAT}"
        );
        Regex::new(&pat).unwrap()
    })
}

fn re_def() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        let pat = format!(r"\\(?:g|e|x)?def\s*\\([A-Za-z@]+)\s*{BRACED_PAT}");
        Regex::new(&pat).unwrap()
    })
}

fn re_csname_def() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        let pat = format!(
            r"\\(?:expandafter\s*)?\\(?:g|e|x)?def\s*\\csname\s*(.*?)\s*\\endcsname\s*{BRACED_PAT}"
        );
        Regex::new(&pat).unwrap()
    })
}

fn re_csname_lookup() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\csname\s*([^\\#]*)#1\s*\\endcsname").unwrap())
}

fn re_braced_arg() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\{((?:[^{}]|\{[^{}]*\})*)\}").unwrap())
}

fn re_slug_cmd() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\[a-zA-Z]+\*?(\{[^}]*\})?").unwrap())
}

fn re_slug_non_alnum() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[^a-z0-9]+").unwrap())
}

fn re_section() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\section\{((?:[^{}]|\{[^{}]*\})*)\}").unwrap())
}

fn re_body_end() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\\bibliography\{|\\begin\{thebibliography\}|\\appendix\b|\\printbibliography")
            .unwrap()
    })
}

fn re_begin_doc() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\begin\{document\}").unwrap())
}

fn re_abstract() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?s)\\begin\{abstract\}(.*?)\\end\{abstract\}").unwrap())
}

fn re_figure() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?s)\\begin\{figure\*?\}(.*?)\\end\{figure\*?\}").unwrap())
}

fn re_includegraphics() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\includegraphics(?:\[[^\]]*\])?\{([^}]+)\}").unwrap())
}

fn re_caption() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\caption\{((?:[^{}]|\{[^{}]*\})*)\}").unwrap())
}

fn re_label() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\label\{([^}]+)\}").unwrap())
}

fn resolve_tex(root: &Path, base: &Path, name: &str) -> Option<PathBuf> {
    for candidate in [base.join(name), root.join(name)] {
        if candidate.is_file() {
            return Some(candidate);
        }
        let with_tex = PathBuf::from(format!("{}.tex", candidate.to_string_lossy()));
        if with_tex.is_file() {
            return Some(with_tex);
        }
    }
    None
}

fn read_text_lossy(path: &Path) -> ResearchResult<String> {
    let bytes = std::fs::read(path).map_err(|e| ResearchError::runtime_error(e.to_string()))?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

pub fn expand_tex(root: &Path, main: &str) -> ResearchResult<String> {
    let mut seen = HashSet::new();
    expand_inner(root, main, &mut seen)
}

fn expand_inner(root: &Path, main: &str, seen: &mut HashSet<PathBuf>) -> ResearchResult<String> {
    let path = root.join(main);
    let raw = read_text_lossy(&path)?;
    let text = strip_latex_comments(&raw);
    let parent = path.parent().unwrap_or(root);
    let mut out = String::with_capacity(text.len());
    let mut last = 0usize;
    for caps in re_input().captures_iter(&text) {
        let full = caps.get(0).unwrap();
        out.push_str(&text[last..full.start()]);
        let name = caps[1].trim();
        if let Some(target) = resolve_tex(root, parent, name) {
            if !seen.contains(&target) {
                if let Ok(rel) = target.strip_prefix(root) {
                    let mut child_seen = seen.clone();
                    child_seen.insert(target.clone());
                    let rel_str = rel.to_string_lossy().replace('\\', "/");
                    let expanded = expand_inner(root, &rel_str, &mut child_seen)?;
                    out.push_str(&expanded);
                    last = full.end();
                    continue;
                }
            }
        }
        out.push_str(full.as_str());
        last = full.end();
    }
    out.push_str(&text[last..]);
    Ok(out)
}

pub fn reachable_tex(root: &Path, main: &str) -> Vec<String> {
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let mut pending = vec![root.join(main)];
    while let Some(path) = pending.pop() {
        if seen.contains(&path) || !path.is_file() {
            continue;
        }
        seen.insert(path.clone());
        let Ok(raw) = read_text_lossy(&path) else {
            continue;
        };
        let text = strip_latex_comments(&raw);
        let parent = path.parent().unwrap_or(root);
        for caps in re_input().captures_iter(&text) {
            if let Some(target) = resolve_tex(root, parent, caps[1].trim()) {
                pending.push(target);
            }
        }
    }
    let mut out: Vec<String> = seen
        .into_iter()
        .filter_map(|p| {
            p.strip_prefix(root)
                .ok()
                .map(|r| r.to_string_lossy().replace('\\', "/"))
        })
        .collect();
    out.sort();
    out
}

fn contains_macro_call(body: &str, name: &str) -> bool {
    let pat = format!(r"\\{}(?![A-Za-z@])", regex::escape(name));
    FancyRegex::new(&pat)
        .ok()
        .and_then(|re| re.is_match(body).ok())
        .unwrap_or(false)
}

pub fn macros(text: &str) -> Value {
    let mut commands = Map::new();
    let mut lookups = Map::new();
    for caps in re_newcommand().captures_iter(text) {
        let name = caps
            .get(1)
            .or_else(|| caps.get(2))
            .map(|m| m.as_str())
            .unwrap_or("");
        let arity: i64 = caps
            .get(3)
            .and_then(|m| m.as_str().parse().ok())
            .unwrap_or(0);
        let default = caps.get(4);
        let body = caps.get(5).map(|m| m.as_str()).unwrap_or("");
        let lookup = if arity == 1 {
            re_csname_lookup().captures(body)
        } else {
            None
        };
        if let Some(lu) = lookup {
            lookups.insert(name.to_string(), Value::String(lu[1].to_string()));
        } else if default.is_none() && !body.contains("\\if") && !contains_macro_call(body, name) {
            commands.insert(name.to_string(), json!([arity, body]));
        }
    }
    for caps in re_def().captures_iter(text) {
        let name = &caps[1];
        let body = &caps[2];
        if !body.contains("\\if") && !contains_macro_call(body, name) {
            commands
                .entry(name.to_string())
                .or_insert_with(|| json!([0, body]));
        }
    }
    let mut tables = Map::new();
    for caps in re_csname_def().captures_iter(text) {
        tables.insert(caps[1].to_string(), Value::String(caps[2].to_string()));
    }
    json!({
        "commands": commands,
        "tables": tables,
        "lookups": lookups,
    })
}

pub fn expand_macros(text: &str, defined: &Value) -> String {
    let empty_map = Map::new();
    let commands = defined
        .get("commands")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);
    let tables = defined
        .get("tables")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);
    let lookups = defined
        .get("lookups")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);

    let mut name_set: HashSet<&str> = HashSet::new();
    for k in commands.keys() {
        name_set.insert(k.as_str());
    }
    for k in lookups.keys() {
        name_set.insert(k.as_str());
    }
    if name_set.is_empty() {
        return text.to_string();
    }
    let mut names: Vec<&str> = name_set.into_iter().collect();
    names.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    let alt = names
        .iter()
        .map(|n| regex::escape(n))
        .collect::<Vec<_>>()
        .join("|");
    let pat =
        format!(r"\\({alt})(?![A-Za-z@])((?:\s*\{{(?:[^{{}}]|\{{[^{{}}]*\}})*\}})*)(\{{\}})?");
    let Ok(re) = FancyRegex::new(&pat) else {
        return text.to_string();
    };

    let mut cur = text.to_string();
    for _ in 0..=names.len() {
        let mut next = String::with_capacity(cur.len());
        let mut last = 0usize;
        let mut pos = 0usize;
        while pos <= cur.len() {
            let Ok(Some(caps)) = re.captures_from_pos(&cur, pos) else {
                break;
            };
            let full = caps.get(0).unwrap();
            next.push_str(&cur[last..full.start()]);
            let name = caps.get(1).unwrap().as_str();
            let raw_args = caps.get(2).map(|m| m.as_str()).unwrap_or("");
            let empty_braces = caps.get(3).map(|m| m.as_str()).unwrap_or("");
            let args: Vec<String> = re_braced_arg()
                .captures_iter(raw_args)
                .map(|c| c[1].to_string())
                .collect();

            let replacement = if let Some(prefix) = lookups.get(name).and_then(Value::as_str) {
                if args.is_empty() {
                    full.as_str().to_string()
                } else {
                    let key = format!("{}{}", prefix, expand_macros(&args[0], defined).trim());
                    if let Some(val) = tables.get(&key).and_then(Value::as_str) {
                        let rest: String = args[1..].iter().map(|a| format!("{{{a}}}")).collect();
                        format!("{val}{rest}{empty_braces}")
                    } else {
                        full.as_str().to_string()
                    }
                }
            } else if let Some(cmd) = commands.get(name).and_then(Value::as_array) {
                let arity = cmd.first().and_then(Value::as_u64).unwrap_or(0) as usize;
                let mut body = cmd.get(1).and_then(Value::as_str).unwrap_or("").to_string();
                let eff_args: &[String] =
                    if arity == 0 && args.first().is_some_and(String::is_empty) {
                        &args[1..]
                    } else {
                        &args[..]
                    };
                if eff_args.len() < arity {
                    full.as_str().to_string()
                } else {
                    for (idx, a) in eff_args.iter().take(arity).enumerate() {
                        body = body.replace(&format!("#{}", idx + 1), a);
                    }
                    let rest: String = eff_args[arity..]
                        .iter()
                        .map(|a| format!("{{{a}}}"))
                        .collect();
                    format!("{body}{rest}")
                }
            } else {
                full.as_str().to_string()
            };
            next.push_str(&replacement);
            last = full.end();
            pos = full.end().max(pos + 1);
        }
        next.push_str(&cur[last..]);
        if next == cur {
            break;
        }
        cur = next;
    }
    cur
}

pub fn slug(title: &str) -> String {
    let text = re_slug_cmd().replace_all(title, " ");
    let cf = py_casefold(&text);
    let cleaned = re_slug_non_alnum().replace_all(&cf, "_");
    let trimmed = cleaned.trim_matches('_');
    if trimmed.is_empty() {
        "section".to_string()
    } else {
        trimmed.to_string()
    }
}

pub fn sections(expanded: &str) -> Vec<Value> {
    let body_end = re_body_end()
        .find(expanded)
        .map(|m| m.start())
        .unwrap_or(expanded.len());
    let body = &expanded[..body_end];
    let begin = re_begin_doc().find(body).map(|m| m.end()).unwrap_or(0);
    let matches: Vec<_> = re_section().captures_iter(&body[begin..]).collect();
    let mut rows = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    if let Some(abs) = re_abstract().captures(body) {
        rows.push(json!({
            "id": "abstract",
            "title": "Abstract",
            "text": abs[1].trim(),
        }));
        seen.insert("abstract".to_string());
    }
    for (idx, caps) in matches.iter().enumerate() {
        let full = caps.get(0).unwrap();
        let start_after = begin + full.end();
        let end = if idx + 1 < matches.len() {
            begin + matches[idx + 1].get(0).unwrap().start()
        } else {
            body.len()
        };
        let title = caps[1].trim();
        let mut sid = slug(title);
        while seen.contains(&sid) {
            sid.push('_');
        }
        seen.insert(sid.clone());
        rows.push(json!({
            "id": sid,
            "title": title,
            "text": body[start_after..end].trim(),
        }));
    }
    rows
}

pub fn figures(expanded: &str) -> Vec<Value> {
    let mut rows = Vec::new();
    for caps in re_figure().captures_iter(expanded) {
        let block = &caps[1];
        for gcaps in re_includegraphics().captures_iter(block) {
            let file = &gcaps[1];
            let caption = re_caption()
                .captures(block)
                .map(|c| c[1].to_string())
                .unwrap_or_default();
            let label = re_label()
                .captures(block)
                .map(|c| c[1].to_string())
                .unwrap_or_default();
            rows.push(json!({
                "file": file,
                "caption": caption,
                "label": label,
            }));
        }
    }
    rows
}

pub fn apply_edits(files: &Map<String, Value>, edits: &[Value]) -> Value {
    let mut current: Map<String, Value> = files.clone();
    let mut applied: Vec<Value> = Vec::new();
    let mut rejected: Vec<Value> = Vec::new();
    for edit in edits {
        let eo = edit.as_object().cloned().unwrap_or_default();
        let old = eo
            .get("old")
            .and_then(|v| match v {
                Value::Null => None,
                Value::String(s) => Some(s.clone()),
                other => Some(other.to_string()),
            })
            .unwrap_or_default();
        let new = eo
            .get("new")
            .and_then(|v| match v {
                Value::Null => None,
                Value::String(s) => Some(s.clone()),
                other => Some(other.to_string()),
            })
            .unwrap_or_default();
        if old.trim().is_empty() || old == new {
            let mut r = eo;
            r.insert("reason".into(), json!("empty or unchanged edit"));
            rejected.push(Value::Object(r));
            continue;
        }
        let mut hits: Vec<(String, usize)> = Vec::new();
        for (rel, v) in &current {
            let text = v.as_str().unwrap_or("");
            let c = text.matches(&old).count();
            if c > 0 {
                hits.push((rel.clone(), c));
            }
        }
        let total: usize = hits.iter().map(|(_, c)| *c).sum();
        if total != 1 {
            let mut r = eo;
            r.insert(
                "reason".into(),
                json!(format!(
                    "old text occurs {total} times across the draft (must be exactly once)"
                )),
            );
            rejected.push(Value::Object(r));
            continue;
        }
        let rel = hits[0].0.clone();
        let text = current[&rel].as_str().unwrap_or("");
        let replaced = text.replacen(&old, &new, 1);
        current.insert(rel.clone(), Value::String(replaced));
        let mut a = eo;
        a.insert("file".into(), Value::String(rel));
        applied.push(Value::Object(a));
    }
    json!({
        "files": current,
        "applied": applied,
        "rejected": rejected,
    })
}

pub fn mark_body_end(main_text: &str, label: &str, unlimited_sections: &[String]) -> String {
    let mut found: Vec<usize> = Vec::new();
    if let Some(m) = re_body_end().find(main_text) {
        found.push(m.start());
    }
    for title in unlimited_sections {
        let pat = format!(
            r"(?i)\\(?:sub){{0,2}}section\*?\{{\s*{}\s*\}}",
            regex::escape(title)
        );
        if let Ok(re) = Regex::new(&pat) {
            if let Some(m) = re.find(main_text) {
                found.push(m.start());
            }
        }
    }
    let at = if let Some(&min_pos) = found.iter().min() {
        min_pos
    } else if let Some(pos) = main_text.rfind("\\end{document}") {
        pos
    } else {
        main_text.len()
    };
    let prefix = main_text[..at].trim_end();
    let end = prefix.len();
    format!(
        "{}\\label{{{}}}{}",
        &main_text[..end],
        label,
        &main_text[end..]
    )
}

// ── Pure-Rust unified diff (compatible with Python difflib.unified_diff) ────

fn split_lines_keepends(s: &str) -> Vec<&str> {
    if s.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let bytes = s.as_bytes();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\n' {
            out.push(&s[start..=i]);
            start = i + 1;
        } else if bytes[i] == b'\r' {
            if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                out.push(&s[start..=i + 1]);
                start = i + 2;
                i += 1;
            } else {
                out.push(&s[start..=i]);
                start = i + 1;
            }
        }
        i += 1;
    }
    if start < bytes.len() {
        out.push(&s[start..]);
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum DiffOp {
    Equal(usize, usize, usize, usize),
    Replace(usize, usize, usize, usize),
    Delete(usize, usize, usize, usize),
    Insert(usize, usize, usize, usize),
}

fn find_longest_match(
    a: &[&str],
    alo: usize,
    ahi: usize,
    b: &[&str],
    blo: usize,
    bhi: usize,
    b2j: &HashMap<&str, Vec<usize>>,
) -> (usize, usize, usize) {
    let mut besti = alo;
    let mut bestj = blo;
    let mut bestsize = 0usize;
    let mut j2len: HashMap<usize, usize> = HashMap::new();
    for (i, line) in a.iter().enumerate().take(ahi).skip(alo) {
        let mut newj2len: HashMap<usize, usize> = HashMap::new();
        if let Some(js) = b2j.get(line) {
            for &j in js {
                if j < blo {
                    continue;
                }
                if j >= bhi {
                    break;
                }
                let k = j2len.get(&j.wrapping_sub(1)).copied().unwrap_or(0) + 1;
                newj2len.insert(j, k);
                if k > bestsize {
                    besti = i + 1 - k;
                    bestj = j + 1 - k;
                    bestsize = k;
                }
            }
        }
        j2len = newj2len;
    }
    while besti > alo && bestj > blo && a[besti - 1] == b[bestj - 1] {
        besti -= 1;
        bestj -= 1;
        bestsize += 1;
    }
    while besti + bestsize < ahi
        && bestj + bestsize < bhi
        && a[besti + bestsize] == b[bestj + bestsize]
    {
        bestsize += 1;
    }
    (besti, bestj, bestsize)
}

fn matching_blocks(a: &[&str], b: &[&str]) -> Vec<(usize, usize, usize)> {
    let mut b2j: HashMap<&str, Vec<usize>> = HashMap::new();
    for (j, &line) in b.iter().enumerate() {
        b2j.entry(line).or_default().push(j);
    }
    let mut queue = vec![(0usize, a.len(), 0usize, b.len())];
    let mut blocks: Vec<(usize, usize, usize)> = Vec::new();
    while let Some((alo, ahi, blo, bhi)) = queue.pop() {
        let (i, j, k) = find_longest_match(a, alo, ahi, b, blo, bhi, &b2j);
        if k > 0 {
            blocks.push((i, j, k));
            if alo < i && blo < j {
                queue.push((alo, i, blo, j));
            }
            if i + k < ahi && j + k < bhi {
                queue.push((i + k, ahi, j + k, bhi));
            }
        }
    }
    blocks.sort_unstable();
    let mut non_adjacent: Vec<(usize, usize, usize)> = Vec::new();
    let (mut i1, mut j1, mut k1) = (0usize, 0usize, 0usize);
    for (i2, j2, k2) in blocks {
        if i1 + k1 == i2 && j1 + k1 == j2 {
            k1 += k2;
        } else {
            if k1 > 0 {
                non_adjacent.push((i1, j1, k1));
            }
            i1 = i2;
            j1 = j2;
            k1 = k2;
        }
    }
    if k1 > 0 {
        non_adjacent.push((i1, j1, k1));
    }
    non_adjacent.push((a.len(), b.len(), 0));
    non_adjacent
}

fn opcodes(a: &[&str], b: &[&str]) -> Vec<DiffOp> {
    let mut ops = Vec::new();
    let (mut i, mut j) = (0usize, 0usize);
    for (ai, bj, size) in matching_blocks(a, b) {
        if i < ai && j < bj {
            ops.push(DiffOp::Replace(i, ai, j, bj));
        } else if i < ai {
            ops.push(DiffOp::Delete(i, ai, j, bj));
        } else if j < bj {
            ops.push(DiffOp::Insert(i, ai, j, bj));
        }
        i = ai + size;
        j = bj + size;
        if size > 0 {
            ops.push(DiffOp::Equal(ai, i, bj, j));
        }
    }
    ops
}

fn grouped_opcodes(a: &[&str], b: &[&str], n: usize) -> Vec<Vec<DiffOp>> {
    let mut codes = opcodes(a, b);
    if codes.is_empty() {
        codes.push(DiffOp::Equal(0, 1, 0, 1));
    }
    if let Some(DiffOp::Equal(i1, i2, j1, j2)) = codes.first().cloned() {
        codes[0] = DiffOp::Equal(
            i1.max(i2.saturating_sub(n)),
            i2,
            j1.max(j2.saturating_sub(n)),
            j2,
        );
    }
    if let Some(DiffOp::Equal(i1, i2, j1, j2)) = codes.last().cloned() {
        let len = codes.len();
        codes[len - 1] = DiffOp::Equal(i1, i2.min(i1 + n), j1, j2.min(j1 + n));
    }
    let nn = n + n;
    let mut groups: Vec<Vec<DiffOp>> = Vec::new();
    let mut group: Vec<DiffOp> = Vec::new();
    for op in codes {
        if let DiffOp::Equal(i1, i2, j1, j2) = op {
            if i2 - i1 > nn {
                group.push(DiffOp::Equal(i1, i2.min(i1 + n), j1, j2.min(j1 + n)));
                groups.push(group);
                group = Vec::new();
                let ni1 = i1.max(i2.saturating_sub(n));
                let nj1 = j1.max(j2.saturating_sub(n));
                group.push(DiffOp::Equal(ni1, i2, nj1, j2));
                continue;
            }
        }
        group.push(op);
    }
    if !group.is_empty() && !(group.len() == 1 && matches!(group[0], DiffOp::Equal(..))) {
        groups.push(group);
    }
    groups
}

fn format_range_unified(start: usize, stop: usize) -> String {
    let mut beginning = start + 1;
    let length = stop - start;
    if length == 1 {
        return beginning.to_string();
    }
    if length == 0 {
        beginning = beginning.saturating_sub(1);
    }
    format!("{beginning},{length}")
}

fn op_bounds(op: &DiffOp) -> (usize, usize, usize, usize) {
    match *op {
        DiffOp::Equal(a, b, c, d)
        | DiffOp::Replace(a, b, c, d)
        | DiffOp::Delete(a, b, c, d)
        | DiffOp::Insert(a, b, c, d) => (a, b, c, d),
    }
}

pub fn unified_diff_single(before: &str, after: &str, fromfile: &str, tofile: &str) -> String {
    let a = split_lines_keepends(before);
    let b = split_lines_keepends(after);
    let mut out = String::new();
    let mut started = false;
    for group in grouped_opcodes(&a, &b, 3) {
        if !started {
            started = true;
            out.push_str(&format!("--- {fromfile}\n"));
            out.push_str(&format!("+++ {tofile}\n"));
        }
        let first = op_bounds(&group[0]);
        let last = op_bounds(group.last().unwrap());
        let file1_range = format_range_unified(first.0, last.1);
        let file2_range = format_range_unified(first.2, last.3);
        out.push_str(&format!("@@ -{file1_range} +{file2_range} @@\n"));
        for op in group {
            match op {
                DiffOp::Equal(i1, i2, _, _) => {
                    for line in &a[i1..i2] {
                        out.push(' ');
                        out.push_str(line);
                    }
                }
                DiffOp::Replace(i1, i2, j1, j2) => {
                    for line in &a[i1..i2] {
                        out.push('-');
                        out.push_str(line);
                    }
                    for line in &b[j1..j2] {
                        out.push('+');
                        out.push_str(line);
                    }
                }
                DiffOp::Delete(i1, i2, _, _) => {
                    for line in &a[i1..i2] {
                        out.push('-');
                        out.push_str(line);
                    }
                }
                DiffOp::Insert(_, _, j1, j2) => {
                    for line in &b[j1..j2] {
                        out.push('+');
                        out.push_str(line);
                    }
                }
            }
        }
    }
    out
}

pub fn unified_patch(original: &Map<String, Value>, revised: &Map<String, Value>) -> String {
    let mut keys: BTreeSet<&str> = BTreeSet::new();
    for k in original.keys() {
        keys.insert(k.as_str());
    }
    for k in revised.keys() {
        keys.insert(k.as_str());
    }
    let mut out = String::new();
    for rel in keys {
        let before = original.get(rel).and_then(Value::as_str).unwrap_or("");
        let after = revised.get(rel).and_then(Value::as_str).unwrap_or("");
        if before == after {
            continue;
        }
        out.push_str(&unified_diff_single(
            before,
            after,
            &format!("a/{rel}"),
            &format!("b/{rel}"),
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_macros_and_unified_patch() {
        let tex = r"\newcommand{\acc}{91.2\%}\expandafter\def\csname num:x\endcsname{42}\newcommand{\nm}[1]{\csname num:#1\endcsname}Score \acc{} and \nm{x}.";
        let defs = macros(tex);
        let exp = expand_macros(r"Score \acc{} and \nm{x}.", &defs);
        assert_eq!(exp, r"Score 91.2\% and 42.");

        let mut a = Map::new();
        a.insert("main.tex".into(), json!("line1\nline2\n"));
        let mut b = Map::new();
        b.insert("main.tex".into(), json!("line1\nline2_edited\n"));
        let patch = unified_patch(&a, &b);
        assert!(patch.contains("--- a/main.tex\n+++ b/main.tex\n"));
        assert!(patch.contains("-line2\n+line2_edited\n"));
    }
}
