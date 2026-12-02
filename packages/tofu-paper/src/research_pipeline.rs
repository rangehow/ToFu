//! Video abstract beat slicing/budgeting/timeline, breakthrough ideation gates/prompts,
//! and multi-paper survey working-set/gap-map normalization.
//!
//! Replaces pure-domain logic from:
//! - `lib/paper/video_abstract.py`
//! - `lib/paper/ideate.py`
//! - `lib/paper/survey.py`

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::bib_citations::normalize_arxiv_id;
use crate::error::{PaperError, PaperResult};

// ── Shared helpers ────────────────────────────────────────────────────────

/// Python-compatible default `json.dumps(val, sort_keys=True, ensure_ascii=False)` using `", "` and `": "`.
fn write_py_json_sorted(val: &Value, out: &mut String) {
    match val {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(s) => {
            out.push_str(&serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string()));
        }
        Value::Array(arr) => {
            out.push('[');
            for (i, item) in arr.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_py_json_sorted(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            let mut sorted: BTreeMap<&str, &Value> = BTreeMap::new();
            for (k, v) in map {
                sorted.insert(k.as_str(), v);
            }
            out.push('{');
            for (i, (k, v)) in sorted.into_iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                out.push_str(&serde_json::to_string(k).unwrap_or_else(|_| "\"\"".to_string()));
                out.push_str(": ");
                write_py_json_sorted(v, out);
            }
            out.push('}');
        }
    }
}

/// Python-compatible default `json.dumps(val, ensure_ascii=False)` preserving insertion order.
fn write_py_json_unsorted(val: &Value, out: &mut String) {
    match val {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(s) => {
            out.push_str(&serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string()));
        }
        Value::Array(arr) => {
            out.push('[');
            for (i, item) in arr.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_py_json_unsorted(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            for (i, (k, v)) in map.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                out.push_str(&serde_json::to_string(k).unwrap_or_else(|_| "\"\"".to_string()));
                out.push_str(": ");
                write_py_json_unsorted(v, out);
            }
            out.push('}');
        }
    }
}

fn py_round_digits(val: f64, digits: i32) -> f64 {
    let factor = 10_f64.powi(digits);
    let scaled = val * factor;
    let floor = scaled.floor();
    let diff = scaled - floor;
    let rounded = if (diff - 0.5).abs() < 1e-12 {
        if (floor as i64) % 2 == 0 {
            floor
        } else {
            floor + 1.0
        }
    } else {
        scaled.round()
    };
    rounded / factor
}

fn slice_chars(s: &str, start: usize, end: usize) -> String {
    s.chars()
        .skip(start)
        .take(end.saturating_sub(start))
        .collect()
}

// ── Video abstract (lib/paper/video_abstract.py) ──────────────────────────

pub const CHARS_PER_SECOND: f64 = 4.2;
pub const MIN_SCENE_S: f64 = 3.0;
pub const MAX_SCENE_S: f64 = 15.0;
pub const DEFAULT_MAX_SCENES: usize = 8;
pub const BEAT_CHAR_BUDGET: usize = 58; // int((15.0 - 1.0) * 4.2) = 58

const BREAK_CHARS: &str = " \t，,、；;：:）)】」』—–/·";

fn md_noise_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?m)^[ \t\f\v\r\n]{0,3}#{1,6}\s*|^[ \t\f\v\r\n]{0,3}[-*+]\s+|^[ \t\f\v\r\n]{0,3}>\s?|\*\*|__|`{1,3}|\[([^\]]+)\]\([^)]*\)|<[^>]+>",
        )
        .unwrap()
    })
}

pub fn video_clean_markdown(text: &str) -> String {
    let cleaned = md_noise_re()
        .replace_all(text, |caps: &regex::Captures| {
            caps.get(1)
                .map(|m| m.as_str().to_string())
                .unwrap_or_else(|| " ".to_string())
        })
        .into_owned();
    cleaned
        .split('\n')
        .map(str::trim)
        .filter(|ln| !ln.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Exact lookbehind-free equivalent of `re.split(r'(?<=[。！？!?…])\s*|(?<=[.!?])\s+', text)`.
pub fn video_sentences(text: &str) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let n = chars.len();
    let mut parts: Vec<String> = Vec::new();
    let mut seg_start_byte = 0usize;
    let mut i = 0usize;

    while i < n {
        let ch = chars[i].1;
        let is_cjk_or_strong = matches!(ch, '。' | '！' | '？' | '!' | '?' | '…');
        let is_ascii_dot = ch == '.';
        if is_cjk_or_strong {
            let cut_end = if i + 1 < n {
                chars[i + 1].0
            } else {
                text.len()
            };
            let piece = text[seg_start_byte..cut_end].trim();
            if !piece.is_empty() {
                parts.push(piece.to_string());
            }
            let mut j = i + 1;
            while j < n && chars[j].1.is_whitespace() {
                j += 1;
            }
            seg_start_byte = if j < n { chars[j].0 } else { text.len() };
            i = j;
            continue;
        }
        if is_ascii_dot && i + 1 < n && chars[i + 1].1.is_whitespace() {
            let cut_end = chars[i + 1].0;
            let piece = text[seg_start_byte..cut_end].trim();
            if !piece.is_empty() {
                parts.push(piece.to_string());
            }
            let mut j = i + 1;
            while j < n && chars[j].1.is_whitespace() {
                j += 1;
            }
            seg_start_byte = if j < n { chars[j].0 } else { text.len() };
            i = j;
            continue;
        }
        i += 1;
    }

    if seg_start_byte < text.len() {
        let tail = text[seg_start_byte..].trim();
        if !tail.is_empty() {
            parts.push(tail.to_string());
        }
    }
    parts
}

pub fn video_hard_split(sent: &str, budget: usize) -> (String, String) {
    let chars: Vec<(usize, char)> = sent.char_indices().collect();
    let win_len = budget.min(chars.len());
    let floor = ((budget as f64) * 0.6).floor().max(1.0) as usize;
    let mut best: Option<usize> = None;
    for &(idx, ch) in chars[..win_len]
        .iter()
        .enumerate()
        .map(|(i, &(_, c))| (i, c))
        .collect::<Vec<_>>()
        .iter()
    {
        if idx >= floor && BREAK_CHARS.contains(ch) {
            best = Some(best.map_or(idx, |b| b.max(idx)));
        }
    }
    let Some(best_idx) = best else {
        let cut_byte = chars.get(win_len).map(|&(b, _)| b).unwrap_or(sent.len());
        return (
            sent[..cut_byte].trim_end().to_string(),
            sent[cut_byte..].trim_start().to_string(),
        );
    };
    let cut_char = if matches!(chars[best_idx].1, ' ' | '\t') {
        best_idx
    } else {
        best_idx + 1
    };
    let cut_byte = chars.get(cut_char).map(|&(b, _)| b).unwrap_or(sent.len());
    (
        sent[..cut_byte].trim_end().to_string(),
        sent[cut_byte..].trim_start().to_string(),
    )
}

pub fn video_split_to_budget(spoken: &str, budget: usize) -> Vec<String> {
    if spoken.chars().count() <= budget {
        return vec![spoken.to_string()];
    }
    let mut pieces: Vec<String> = Vec::new();
    let mut cur = String::new();
    let sents = {
        let s = video_sentences(spoken);
        if s.is_empty() {
            vec![spoken.to_string()]
        } else {
            s
        }
    };
    for mut sent in sents {
        while sent.chars().count() > budget {
            let (head, rest) = video_hard_split(&sent, budget);
            sent = rest;
            if head.is_empty() {
                break;
            }
            if !cur.is_empty() {
                pieces.push(std::mem::take(&mut cur));
            }
            pieces.push(head);
        }
        if sent.is_empty() {
            continue;
        }
        if cur.is_empty() {
            cur = sent;
        } else if cur.chars().count() + 1 + sent.chars().count() <= budget {
            cur.push(' ');
            cur.push_str(&sent);
        } else {
            pieces.push(std::mem::take(&mut cur));
            cur = sent;
        }
    }
    if !cur.is_empty() {
        pieces.push(cur);
    }
    if pieces.is_empty() {
        vec![spoken.chars().take(budget).collect()]
    } else {
        pieces
    }
}

pub fn video_salient_terms(text: &str) -> HashMap<String, usize> {
    let clean: Vec<char> = text.chars().filter(|c| c.is_alphanumeric()).collect();
    let mut freq: HashMap<String, usize> = HashMap::new();
    for w in clean.windows(2) {
        let mut bg = String::with_capacity(8);
        bg.push(w[0]);
        bg.push(w[1]);
        *freq.entry(bg).or_insert(0) += 1;
    }
    freq
}

pub fn video_split_balanced(spoken: &str, budget: usize) -> Vec<String> {
    let len = spoken.chars().count();
    if len <= budget {
        return vec![spoken.to_string()];
    }
    let n = ((len as f64) / (budget as f64)).ceil() as usize;
    let target = ((len as f64) / (n as f64)).ceil() as usize;
    let mut pieces: Vec<String> = Vec::new();
    let mut rest = spoken.to_string();
    while !rest.is_empty() && pieces.len() < n.saturating_sub(1) {
        let (head, tail) = video_hard_split(&rest, target);
        rest = tail;
        if head.is_empty() {
            break;
        }
        pieces.push(head);
    }
    if !rest.is_empty() {
        pieces.push(rest);
    }
    let filtered: Vec<String> = pieces.into_iter().filter(|p| !p.is_empty()).collect();
    if filtered.is_empty() {
        vec![spoken.chars().take(budget).collect()]
    } else {
        filtered
    }
}

pub fn video_compress_caption(index: usize, total: usize, lang: &str) -> String {
    if total > 0 && index > 0 {
        if lang == "en" {
            return format!("Key point {index} of {total}");
        }
        return format!("要点 {index} / {total}");
    }
    if lang == "en" {
        "Key point".to_string()
    } else {
        "要点".to_string()
    }
}

pub fn video_timeline(
    beats: &[Value],
    chars_per_second: f64,
    min_scene_s: f64,
    max_scene_s: f64,
) -> PaperResult<Vec<Value>> {
    let mut scenes: Vec<Value> = Vec::new();
    let mut cursor: f64 = 0.0;
    for (idx, beat) in beats.iter().enumerate() {
        let i = idx + 1;
        let obj = beat
            .as_object()
            .ok_or_else(|| PaperError::value_error("beat must be an object"))?;
        let spoken = obj.get("text").and_then(Value::as_str).unwrap_or("");
        let dur_raw = min_scene_s.max((spoken.chars().count() as f64) / chars_per_second);
        if dur_raw >= max_scene_s {
            return Err(PaperError::value_error(format!(
                "beat {i} needs {dur_raw:.1}s (> {max_scene_s}s ceiling) after budgeting — the split step failed to bound it"
            )));
        }
        let dur = py_round_digits(dur_raw, 3);
        let start = py_round_digits(cursor, 3);
        let end = py_round_digits(cursor + dur, 3);
        let on_screen = obj.get("on_screen").and_then(Value::as_str).unwrap_or("");
        let visual = obj.get("visual").and_then(Value::as_str).unwrap_or("");
        let assets = obj
            .get("assets")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        scenes.push(json!({
            "id": format!("scene-{i:03}"),
            "start": start,
            "end": end,
            "text": spoken,
            "on_screen": on_screen,
            "visual": visual,
            "assets": assets,
        }));
        cursor = end;
    }
    Ok(scenes)
}

pub fn slice_abstract_beats(source_text: &str, max_scenes: usize, lang: &str) -> Vec<Value> {
    let clean = video_clean_markdown(source_text);
    let sents = video_sentences(&clean);
    if sents.is_empty() {
        return Vec::new();
    }
    let terms = video_salient_terms(&clean);
    let max_scenes = max_scenes.max(1);
    let per = 1usize.max(sents.len() / max_scenes);
    let mut segments: Vec<&[String]> = Vec::new();
    for i in 0..max_scenes {
        let lo = i * per;
        if lo >= sents.len() {
            break;
        }
        let hi = if i == max_scenes - 1 {
            sents.len()
        } else {
            sents.len().min(lo + per)
        };
        segments.push(&sents[lo..hi]);
    }

    let salience = |sent: &str| -> f64 {
        let body: Vec<char> = sent.chars().filter(|c| c.is_alphanumeric()).collect();
        if body.len() < 2 {
            return 0.0;
        }
        let mut total = 0usize;
        for w in body.windows(2) {
            let mut bg = String::with_capacity(8);
            bg.push(w[0]);
            bg.push(w[1]);
            total += terms.get(&bg).copied().unwrap_or(0);
        }
        (total as f64) / ((body.len() - 1) as f64)
    };

    let mut raw_beats: Vec<String> = Vec::new();
    for seg in segments {
        if seg.is_empty() {
            continue;
        }
        // Python `max(seg, key=salience)` keeps the FIRST maximum on tie.
        let mut best_sent = &seg[0];
        let mut best_score = salience(best_sent);
        for candidate in &seg[1..] {
            let sc = salience(candidate);
            if sc > best_score {
                best_score = sc;
                best_sent = candidate;
            }
        }
        let spoken = video_split_to_budget(best_sent, BEAT_CHAR_BUDGET)
            .into_iter()
            .next()
            .unwrap_or_default();
        raw_beats.push(spoken);
    }

    let total = raw_beats.len();
    raw_beats
        .into_iter()
        .enumerate()
        .map(|(idx, spoken)| {
            json!({
                "text": spoken,
                "on_screen": video_compress_caption(idx + 1, total, lang),
                "visual": "",
            })
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
pub fn bound_and_timeline_abstract_beats(
    beats: &[Value],
    max_scenes: usize,
    capacity: usize,
    chars_per_second: f64,
    min_scene_s: f64,
    max_scene_s: f64,
    lang: &str,
) -> PaperResult<Vec<Value>> {
    let overrun_tol =
        1.15_f64.min((MAX_SCENE_S - 0.5) * CHARS_PER_SECOND / (BEAT_CHAR_BUDGET as f64));
    let absorb = ((BEAT_CHAR_BUDGET as f64) * overrun_tol).floor() as usize;
    let mut bounded: Vec<Value> = Vec::new();
    for beat in beats {
        let Some(obj) = beat.as_object() else {
            continue;
        };
        let spoken = obj.get("text").and_then(Value::as_str).unwrap_or("").trim();
        if spoken.is_empty() {
            continue;
        }
        let caption = obj
            .get("on_screen")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let visual = obj
            .get("visual")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let assets = obj
            .get("assets")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let pieces = if spoken.chars().count() <= absorb {
            vec![spoken.to_string()]
        } else {
            video_split_balanced(spoken, BEAT_CHAR_BUDGET)
        };
        let usable = !caption.is_empty()
            && caption.chars().count() <= capacity
            && !pieces.iter().any(|p| p == caption);
        for piece in pieces {
            let cap = if usable {
                caption.to_string()
            } else {
                video_compress_caption(bounded.len() + 1, max_scenes, lang)
            };
            bounded.push(json!({
                "text": piece,
                "on_screen": cap,
                "visual": visual,
                "assets": assets,
            }));
        }
        if bounded.len() >= max_scenes {
            break;
        }
    }
    bounded.truncate(max_scenes);
    if bounded.is_empty() {
        return Ok(Vec::new());
    }
    video_timeline(&bounded, chars_per_second, min_scene_s, max_scene_s)
}

// ── Ideate pure gates & prompts (lib/paper/ideate.py) ─────────────────────

pub const IDEATE_GATE_THRESHOLD: f64 = 4.0;
pub const IDEATE_NOVELTY_RETRIEVAL_K: usize = 5;
pub const MAX_RETRIEVAL_QUERY_CHARS: usize = 160;
const FALLBACK_QUERY_TERMS: usize = 8;
const DOMAIN_TERM_MIN_SHARE: f64 = 0.5;

pub const IDEATE_RUBRIC_AXES: &[&str] = &["novelty", "falsifiability", "mechanism_depth", "value"];

const REQUIRED_IDEA_FIELDS: &[&str] = &[
    "title",
    "kind",
    "linked_gap_id",
    "corpus_anchor_id",
    "corpus_delta",
    "core_mechanism",
    "novelty_claim",
    "falsifiable_prediction",
    "why_not_AB",
];

const KIND_SYNONYMS: &[(&str, &str)] = &[
    ("methodology", "methodology"),
    ("method", "methodology"),
    ("algorithm", "methodology"),
    ("architecture", "methodology"),
    ("model", "methodology"),
    ("system", "methodology"),
    ("technique", "methodology"),
    ("approach", "methodology"),
    ("framework", "methodology"),
    ("novelty", "methodology"),
    ("theory", "methodology"),
    ("analysis", "analysis"),
    ("empirical", "analysis"),
    ("empirical study", "analysis"),
    ("study", "analysis"),
    ("evaluation", "analysis"),
    ("benchmark", "analysis"),
    ("measurement", "analysis"),
    ("survey", "analysis"),
];

const QUERY_STOPWORDS: &[&str] = &[
    "a", "an", "the", "of", "for", "and", "or", "to", "in", "on", "with", "by", "via", "using",
    "from", "into", "at", "as", "is", "are", "be", "that", "this", "these", "those", "it", "its",
    "their", "our", "we", "can", "may", "instead", "based", "towards", "toward", "novel", "new",
    "approach",
];

const STRIP_QUERY_PUNCT: &str = "*()[]{}\"'`,;:!?/\\|<>+=~^$#@&—–“”‘’";

pub fn sanitize_retrieval_query(raw: Option<&str>, max_chars: usize) -> String {
    let Some(s) = raw else {
        return String::new();
    };
    let chars: Vec<char> = s.chars().collect();
    let mut buf = String::with_capacity(s.len());
    for (i, &ch) in chars.iter().enumerate() {
        if STRIP_QUERY_PUNCT.contains(ch) {
            buf.push(' ');
        } else if ch == '.' {
            let next_is_digit = chars
                .get(i + 1)
                .map(|c| c.is_ascii_digit())
                .unwrap_or(false);
            if next_is_digit {
                buf.push('.');
            } else {
                buf.push(' ');
            }
        } else {
            buf.push(ch);
        }
    }
    let collapsed = buf.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= max_chars {
        return collapsed;
    }
    let cut: String = collapsed.chars().take(max_chars).collect();
    if let Some(sp) = cut.rfind(' ') {
        if sp > 0 {
            return cut[..sp].trim().to_string();
        }
    }
    cut.trim().to_string()
}

pub fn fallback_retrieval_query(idea: &Value) -> String {
    let title = idea
        .as_object()
        .and_then(|o| o.get("title"))
        .and_then(Value::as_str);
    let cleaned = sanitize_retrieval_query(title, MAX_RETRIEVAL_QUERY_CHARS);
    let words: Vec<&str> = cleaned.split_whitespace().collect();
    let terms: Vec<&str> = words
        .iter()
        .copied()
        .filter(|w| !QUERY_STOPWORDS.contains(&w.to_lowercase().as_str()))
        .collect();
    let chosen = if terms.is_empty() { &words } else { &terms };
    chosen
        .iter()
        .take(FALLBACK_QUERY_TERMS)
        .copied()
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn build_retrieval_query(idea: &Value) -> (String, &'static str) {
    let rq = idea
        .as_object()
        .and_then(|o| o.get("retrieval_query"))
        .and_then(Value::as_str);
    let supplied = sanitize_retrieval_query(rq, MAX_RETRIEVAL_QUERY_CHARS);
    if !supplied.is_empty() && supplied.split_whitespace().count() >= 2 {
        return (supplied, "model");
    }
    (fallback_retrieval_query(idea), "fallback")
}

pub fn split_identity_domain(queries: &[String]) -> Vec<Value> {
    let toks: Vec<Vec<&str>> = queries
        .iter()
        .map(|q| q.split_whitespace().collect())
        .collect();
    let n = toks.iter().filter(|t| !t.is_empty()).count();
    if n <= 1 {
        return toks
            .into_iter()
            .map(|t| json!({"identity": t, "domain": []}))
            .collect();
    }
    let mut seen: HashMap<String, usize> = HashMap::new();
    for t in &toks {
        let uniq: HashSet<String> = t.iter().map(|w| w.to_lowercase()).collect();
        for w in uniq {
            *seen.entry(w).or_insert(0) += 1;
        }
    }
    let cut = 2usize.max(((n as f64) * DOMAIN_TERM_MIN_SHARE).floor() as usize);
    toks.into_iter()
        .map(|t| {
            let mut identity = Vec::new();
            let mut domain = Vec::new();
            for w in t {
                if seen.get(&w.to_lowercase()).copied().unwrap_or(0) < cut {
                    identity.push(w);
                } else {
                    domain.push(w);
                }
            }
            json!({"identity": identity, "domain": domain})
        })
        .collect()
}

pub fn normalize_kind(raw: &Value) -> (&'static str, bool) {
    let raw_str = raw.as_str();
    let txt = raw_str.map(|s| s.trim().to_lowercase()).unwrap_or_default();
    let out = if let Some(&(_, mapped)) = KIND_SYNONYMS.iter().find(|&&(k, _)| k == txt) {
        mapped
    } else if let Some(&(_, mapped)) = KIND_SYNONYMS.iter().find(|&&(k, _)| txt.contains(k)) {
        mapped
    } else {
        "methodology"
    };
    let changed = raw_str != Some(out);
    (out, changed)
}

pub fn ideate_lang_key(lang: &str) -> String {
    let l = if lang.is_empty() { "en" } else { lang };
    format!("ideate:{l}")
}

pub fn structural_gate(idea: &Value, valid_gap_ids: &HashSet<String>) -> Option<String> {
    let Some(obj) = idea.as_object() else {
        return Some("not a dict".to_string());
    };
    for &f in REQUIRED_IDEA_FIELDS {
        let ok = obj
            .get(f)
            .and_then(Value::as_str)
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false);
        if !ok {
            return Some(format!("missing/empty required field: {f}"));
        }
    }
    let gid = obj
        .get("linked_gap_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if !valid_gap_ids.contains(gid) {
        return Some(format!(
            "linked_gap_id '{gid}' does not match any library-verified open_gap (invented problem — no evidence it solves a real gap)"
        ));
    }
    None
}

pub fn coerce_score(v: &Value) -> Option<i64> {
    let f = match v {
        Value::Number(n) => n.as_f64()?,
        Value::String(s) => s.trim().parse::<f64>().ok()?,
        Value::Bool(b) => {
            if *b {
                1.0
            } else {
                0.0
            }
        }
        _ => return None,
    };
    if !f.is_finite() {
        return None;
    }
    let n = py_round_digits(f, 0) as i64;
    Some(n.clamp(1, 5))
}

pub fn compact_gaps(open_gaps: &Value) -> String {
    let mut gaps: Vec<Value> = Vec::new();
    let extra_keys = [
        "low_confidence",
        "confidence",
        "evidence_confidence",
        "evidence_tiers",
        "library_evidence_count",
        "grounded_evidence_count",
        "counterevidence",
        "counter_evidence",
        "failure_cause",
    ];
    if let Some(arr) = open_gaps
        .as_object()
        .and_then(|o| o.get("open_gaps"))
        .and_then(Value::as_array)
    {
        for g in arr {
            let Some(obj) = g.as_object() else {
                continue;
            };
            let id_val = match obj.get("id") {
                Some(v) if !v.is_null() && v.as_str().map(|s| !s.is_empty()).unwrap_or(true) => v,
                _ => continue,
            };
            let mut item = Map::new();
            item.insert("id".into(), id_val.clone());
            item.insert(
                "gap".into(),
                obj.get("gap")
                    .cloned()
                    .unwrap_or_else(|| Value::String(String::new())),
            );
            item.insert(
                "why_open".into(),
                obj.get("why_open")
                    .cloned()
                    .unwrap_or_else(|| Value::String(String::new())),
            );
            item.insert(
                "kind_hint".into(),
                obj.get("kind_hint")
                    .cloned()
                    .unwrap_or_else(|| Value::String(String::new())),
            );
            let evidence = obj
                .get("evidence")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            item.insert("evidence".into(), Value::Array(evidence));
            for key in extra_keys {
                if let Some(v) = obj.get(key) {
                    item.insert(key.into(), v.clone());
                }
            }
            gaps.push(Value::Object(item));
        }
    }
    let mut out = String::new();
    write_py_json_unsorted(&json!({"open_gaps": gaps}), &mut out);
    out
}

pub fn excluded_corpus_ids(open_gaps: &Value) -> Vec<String> {
    let mut set: HashSet<String> = HashSet::new();
    if let Some(obj) = open_gaps.as_object() {
        for key in ["excluded_corpus_ids", "excluded_papers"] {
            if let Some(arr) = obj.get(key).and_then(Value::as_array) {
                for row in arr {
                    let target = if let Some(m) = row.as_object() {
                        m.get("arxiv_id").unwrap_or(&Value::Null)
                    } else {
                        row
                    };
                    let norm = normalize_arxiv_id(target);
                    if !norm.is_empty() {
                        set.insert(norm);
                    }
                }
            }
        }
    }
    let mut out: Vec<String> = set.into_iter().collect();
    out.sort();
    out
}

pub fn valid_gap_ids(open_gaps: &Value) -> HashSet<String> {
    let mut ids = HashSet::new();
    if let Some(arr) = open_gaps
        .as_object()
        .and_then(|o| o.get("open_gaps"))
        .and_then(Value::as_array)
    {
        for g in arr {
            if let Some(s) = g
                .as_object()
                .and_then(|o| o.get("id"))
                .and_then(Value::as_str)
            {
                let t = s.trim();
                if !t.is_empty() {
                    ids.insert(t.to_string());
                }
            }
        }
    }
    ids
}

pub fn gap_by_id<'a>(open_gaps: &'a Value, gid: &str) -> Option<&'a Value> {
    open_gaps
        .as_object()?
        .get("open_gaps")?
        .as_array()?
        .iter()
        .find(|g| {
            g.as_object()
                .and_then(|o| o.get("id"))
                .and_then(Value::as_str)
                == Some(gid)
        })
}

fn value_as_py_str(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => "None".to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => if *b { "True" } else { "False" }.to_string(),
        Some(other) => other.to_string(),
    }
}

pub fn judge_system_prompt(lang: &str) -> String {
    let zh = lang.starts_with("zh");
    if zh {
        let head = "你是一位严格的审稿人,正在判定一个研究 idea 是否真正新颖,还是「A+B 缝合」。\n\
**新颖性只能相对下面【检索到的近邻集合】判定,不许用 idea 自报的 prior_art 糊弄。**\n\
尤其要对比 idea 的 core_mechanism 与近邻里【最接近的那一篇】:差异是\n\
**机理级(mechanism-level,新的原理/机制)还是参数级(parameter-level,换数据集/\n\
换 backbone/两个已有模块拼接)**?parameter-level 增量的 novelty 轴最高只能给 2。\n";
        let axes =
            "四轴打分(1-5 整数):novelty(相对检索近邻的新颖度)、falsifiability(预测可否证伪)、\
mechanism_depth(是否解释了为什么而非只描述做什么)、value(若成立是否真解决 linked gap)。";
        let fmt = "只返回一个 JSON:{\"mechanism_delta\":\"mechanism-level|parameter-level\",\
\"closest_neighbor\":\"arxiv_id\",\"scores\":{\"novelty\":n,\"falsifiability\":n,\
\"mechanism_depth\":n,\"value\":n},\"justifications\":{轴:一句话},\"verdict\":\"一句话\"}";
        format!("{head}\n{axes}\n\n{fmt}")
    } else {
        let head = "You are a strict reviewer judging whether a research idea is genuinely novel or an \"A+B stitch\".\n\
**Judge novelty ONLY against the RETRIEVED NEIGHBORS below — do NOT let the idea's self-reported prior_art off the hook.**\n\
Compare the idea's core_mechanism against the CLOSEST retrieved paper: is the delta **mechanism-level (a new principle/mechanism) or parameter-level (new dataset / new backbone / two existing modules glued together)**? A parameter-level delta caps the novelty axis at 2.\n";
        let axes = "Score four axes (integers 1-5): novelty (vs retrieved neighbors), falsifiability, mechanism_depth (explains WHY not just WHAT), value (does it truly solve the linked gap).";
        let fmt = "Return ONLY one JSON: {\"mechanism_delta\":\"mechanism-level|parameter-level\",\"closest_neighbor\":\"arxiv_id\",\"scores\":{\"novelty\":n,\"falsifiability\":n,\"mechanism_depth\":n,\"value\":n},\"justifications\":{axis:one-line},\"verdict\":\"one-line\"}";
        format!("{head}\n{axes}\n\n{fmt}")
    }
}

pub fn judge_evidence_prompt(idea: &Value, prior_set: &Value, gap: Option<&Value>) -> String {
    let mut neigh_lines: Vec<String> = Vec::new();
    if let Some(arr) = prior_set
        .as_object()
        .and_then(|o| o.get("retrieved"))
        .and_then(Value::as_array)
    {
        for row in arr {
            if let Some(m) = row.as_object() {
                let aid = m.get("arxiv_id").and_then(Value::as_str).unwrap_or("");
                let title = m.get("title").and_then(Value::as_str).unwrap_or("");
                let summary = m.get("summary").and_then(Value::as_str).unwrap_or("");
                neigh_lines.push(format!("- arXiv:{aid}  {title}\n    {summary}"));
            }
        }
    }
    let neighbors = if neigh_lines.is_empty() {
        "(retrieval returned nothing)".to_string()
    } else {
        neigh_lines.join("\n")
    };
    let gap_txt = match gap {
        Some(g) if !g.is_null() && g.as_object().map(|m| !m.is_empty()).unwrap_or(false) => {
            compact_gaps(&json!({"open_gaps": [g]}))
        }
        _ => "(no linked gap)".to_string(),
    };
    let get_field = |k: &str| value_as_py_str(idea.as_object().and_then(|o| o.get(k)));
    let idea_txt = format!(
        "title: {}\nkind: {}\ncorpus_anchor_id: {}\ncorpus_delta: {}\nfailure_cause: {}\nnew_invariant: {}\nintervention_level: {}\ncore_mechanism: {}\nnovelty_claim: {}\nfalsifiable_prediction: {}\nwhy_not_AB: {}",
        get_field("title"),
        get_field("kind"),
        get_field("corpus_anchor_id"),
        get_field("corpus_delta"),
        get_field("failure_cause"),
        get_field("new_invariant"),
        get_field("intervention_level"),
        get_field("core_mechanism"),
        get_field("novelty_claim"),
        get_field("falsifiable_prediction"),
        get_field("why_not_AB"),
    );
    format!(
        "## LINKED GAP\n{gap_txt}\n\n## RETRIEVED NEIGHBORS (the ONLY novelty basis)\n{neighbors}\n\n## IDEA\n{idea_txt}"
    )
}

pub fn judge_messages(idea: &Value, prior_set: &Value, gap: Option<&Value>, lang: &str) -> Value {
    json!([
        {"role": "system", "content": judge_system_prompt(lang)},
        {"role": "user", "content": judge_evidence_prompt(idea, prior_set, gap)},
    ])
}

pub fn score_judge_parsed(parsed: &Value) -> Option<Value> {
    let obj = parsed.as_object()?;
    let raw_scores = obj.get("scores").and_then(Value::as_object);
    let mut scores = Map::new();
    let mut sum: i64 = 0;
    let mut count: usize = 0;
    for &axis in IDEATE_RUBRIC_AXES {
        if let Some(v) = raw_scores.and_then(|m| m.get(axis)) {
            if let Some(s) = coerce_score(v) {
                scores.insert(axis.into(), json!(s));
                sum += s;
                count += 1;
            }
        }
    }
    if count == 0 {
        return None;
    }

    let delta = obj
        .get("mechanism_delta")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_lowercase();
    let mut novelty_capped = false;
    if delta == "parameter-level" {
        if let Some(nov) = scores.get("novelty").and_then(Value::as_i64) {
            if nov > 2 {
                sum -= nov - 2;
                scores.insert("novelty".into(), json!(2));
                novelty_capped = true;
            }
        }
    }
    let overall = py_round_digits((sum as f64) / (count as f64), 2);
    let mut justifs = Map::new();
    if let Some(jm) = obj.get("justifications").and_then(Value::as_object) {
        for (k, v) in jm {
            let s = match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            justifs.insert(k.clone(), Value::String(s));
        }
    }
    let closest_neighbor = obj
        .get("closest_neighbor")
        .map(normalize_arxiv_id)
        .unwrap_or_default();
    let verdict = obj
        .get("verdict")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();

    Some(json!({
        "scores": Value::Object(scores),
        "overall": overall,
        "mechanism_delta": delta,
        "closest_neighbor": closest_neighbor,
        "justifications": Value::Object(justifs),
        "verdict": verdict,
        "novelty_capped": novelty_capped,
    }))
}

fn bounded_candidate_value(value: &Value, depth: usize) -> Value {
    match value {
        Value::String(s) => Value::String(s.chars().take(4000).collect()),
        _ if depth >= 3 => Value::String("[nested value omitted]".to_string()),
        Value::Object(map) => {
            let mut out = Map::new();
            for (k, v) in map.iter().take(40) {
                if matches!(
                    k.as_str(),
                    "original_candidate" | "candidate_audit" | "repair_records"
                ) {
                    continue;
                }
                let k_trunc: String = k.chars().take(120).collect();
                out.insert(k_trunc, bounded_candidate_value(v, depth + 1));
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(
            arr.iter()
                .take(24)
                .map(|v| bounded_candidate_value(v, depth + 1))
                .collect(),
        ),
        Value::Null | Value::Bool(_) | Value::Number(_) => value.clone(),
    }
}

fn arxiv_citation_in_text_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\d{4}\.\d{4,5}(?:v\d+)?").unwrap())
}

fn find_explicit_arxiv_citations(text: &str) -> HashSet<String> {
    let mut out = HashSet::new();
    for m in arxiv_citation_in_text_re().find_iter(text) {
        let prev_ok = match text[..m.start()].chars().next_back() {
            None => true,
            Some(c) => !(c.is_alphanumeric() || c == '_' || c == '.'),
        };
        let next_ok = match text[m.end()..].chars().next() {
            None => true,
            Some(c) => !c.is_ascii_digit(),
        };
        if prev_ok && next_ok {
            let norm = normalize_arxiv_id(&Value::String(m.as_str().to_string()));
            if !norm.is_empty() {
                out.insert(norm);
            }
        }
    }
    out
}

pub fn repair_candidate(raw: &Value, open_gaps: &Value) -> Value {
    let original = bounded_candidate_value(raw, 0);
    let mut serialized = String::new();
    write_py_json_sorted(&original, &mut serialized);
    let mut hasher = Sha256::new();
    hasher.update(serialized.as_bytes());
    let digest = &hex::encode(hasher.finalize())[..20];

    let mut idea: Map<String, Value> = match &original {
        Value::Object(m) => m.clone(),
        _ => {
            let mut m = Map::new();
            m.insert("raw_candidate".into(), original.clone());
            m
        }
    };
    idea.insert(
        "candidate_id".into(),
        Value::String(format!("idea_{digest}")),
    );
    idea.insert("original_candidate".into(), original);

    let mut records: Vec<Value> = Vec::new();
    let change = |idea: &mut Map<String, Value>,
                  records: &mut Vec<Value>,
                  field: &str,
                  value: Value,
                  reason: &str| {
        let before = idea.get(field).cloned().unwrap_or(Value::Null);
        if before != value {
            records.push(json!({
                "field": field,
                "before": before,
                "after": value,
                "reason": reason,
            }));
            idea.insert(field.into(), value);
        }
    };

    if raw.is_object() {
        let kind_val = idea.get("kind").cloned().unwrap_or(Value::Null);
        let (kind, changed) = normalize_kind(&kind_val);
        change(
            &mut idea,
            &mut records,
            "kind",
            Value::String(kind.to_string()),
            "template metadata normalization",
        );
        if changed {
            idea.insert("kind_normalized".into(), Value::Bool(true));
        }

        if let Some(gid) = idea
            .get("linked_gap_id")
            .and_then(Value::as_str)
            .map(str::to_string)
        {
            let want = gid.trim().to_lowercase();
            let mut matches: Vec<String> = Vec::new();
            if let Some(arr) = open_gaps
                .as_object()
                .and_then(|o| o.get("open_gaps"))
                .and_then(Value::as_array)
            {
                for g in arr {
                    if let Some(id_s) = g
                        .as_object()
                        .and_then(|o| o.get("id"))
                        .and_then(Value::as_str)
                    {
                        if id_s.trim().to_lowercase() == want {
                            matches.push(id_s.to_string());
                        }
                    }
                }
            }
            if matches.len() == 1 {
                change(
                    &mut idea,
                    &mut records,
                    "linked_gap_id",
                    Value::String(matches.remove(0)),
                    "unique exact ID formatting match",
                );
            }
        }

        let current_gid = idea
            .get("linked_gap_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        let mut evidence: HashSet<String> = HashSet::new();
        if let Some(gap) = gap_by_id(open_gaps, current_gid) {
            if let Some(arr) = gap
                .as_object()
                .and_then(|o| o.get("evidence"))
                .and_then(Value::as_array)
            {
                for a in arr {
                    let n = normalize_arxiv_id(a);
                    if !n.is_empty() {
                        evidence.insert(n);
                    }
                }
            }
        }

        let anchor_val = idea.get("corpus_anchor_id").cloned();
        match anchor_val {
            Some(Value::String(ref a)) if !a.trim().is_empty() => {
                let normalized = normalize_arxiv_id(&Value::String(a.clone()));
                if evidence.contains(&normalized) {
                    change(
                        &mut idea,
                        &mut records,
                        "corpus_anchor_id",
                        Value::String(normalized),
                        "verified anchor ID normalization",
                    );
                }
            }
            None | Some(Value::Null) | Some(Value::String(_)) | Some(Value::Bool(false)) => {
                let delta_str = idea
                    .get("corpus_delta")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let citations = find_explicit_arxiv_citations(delta_str);
                if citations.len() == 1 && citations.is_subset(&evidence) {
                    let only = citations.into_iter().next().unwrap();
                    change(
                        &mut idea,
                        &mut records,
                        "corpus_anchor_id",
                        Value::String(only),
                        "unique explicit corpus_delta citation verified in linked gap",
                    );
                }
            }
            _ => {}
        }
    }

    idea.insert("repair_records".into(), Value::Array(records));
    Value::Object(idea)
}

pub fn ideate_system_prompt(lang: &str, n_ideas: i64) -> String {
    let zh = lang.starts_with("zh");
    if zh {
        format!(
            "你是一位有品位的资深研究员,正在为一个方向提出 {n_ideas} 个**真正新颖**的研究 idea。\n\
铁律:每个 idea 必须 `linked_gap_id` 指向给定 open_gaps 里的一个真实 id —— \
**不许凭空发明问题**。core_mechanism 要讲清「为什么 work」的机理,不是操作步骤;\
why_not_AB 要正面回答「为什么这不是两个已有件的拼接」;novelty_claim 有证据时引用具体 arxiv_id。\
先做一轮静默淘汰：凡是可概括成「已有指标/监测器/损失/模块 + 新场景」的候选都替换掉。\
方法类 idea 必须从 gap 的 failure_cause 出发，提出一个能主动改变系统因果动力学的\
new_invariant；优先改变 representation/objective/architecture/algorithm/protocol，\
不能只在失败后检测、切换阈值或包一层防御。若含反应式组件，必须说明它如何改变状态转移，\
而不是只报警。多个 idea 要来自不同的因果机制族，不是同一指标的改写。\
每个 idea 还必须从 linked gap 的 evidence 中选一个 `corpus_anchor_id`，并用 \
`corpus_delta` 说明对该论文真实机制改了哪一处；库外近邻只能辅助查新，不能替代语料锚点。\
字段值不要带 \"N/A\"/\"不适用\" 之类的占位前缀；某字段对该 idea 确实不适用时，\
直接给空字符串 \"\"。\
只返回 JSON:{{\"ideas\":[{{...}} × {n_ideas}]}},每个 idea 含 title/kind/linked_gap_id/\
corpus_anchor_id/corpus_delta/failure_cause/new_invariant/intervention_level/\
core_mechanism/novelty_claim/\
prior_art/falsifiable_prediction/why_not_AB。\
**kind 只能是 methodology 或 analysis 两个值之一**\
(提出新方法/新机制写 methodology；做度量/实证分析写 analysis)，\
可参考对应 open_gap 的 kind_hint。\
另必须给 `retrieval_query`：3-8 个用于检索相似论文的**术语**（空格分隔，\
不要标点/星号/整句）—— 它会被直接送进论文搜索 API，整段描述会使检索失效。"
        )
    } else {
        format!(
            "You are a tasteful senior researcher proposing {n_ideas} GENUINELY NOVEL ideas for a direction.\n\
Iron rule: every idea MUST set linked_gap_id to a real id from the given open_gaps \
— do NOT invent your own problem. core_mechanism must explain WHY it works (a \
mechanism, not steps); why_not_AB must directly answer why this is not two existing \
pieces glued; novelty_claim should cite a concrete arxiv_id where evidence supports it. \
First run a silent rejection pass: replace any candidate that can be summarized as \
\"an existing metric, monitor, loss, or module applied to a new setting\". A methodology \
idea must start from the gap's failure_cause and introduce a new_invariant that \
proactively changes the system's causal dynamics. Prefer interventions at the \
representation, objective, architecture, algorithm, or protocol level; a detector, \
threshold switch, or defensive wrapper is insufficient unless you explain how it \
changes the state transition rather than merely raising an alarm. Ideas must span \
different causal mechanism families, not paraphrases of one diagnostic signal. \
Every idea must also choose a `corpus_anchor_id` from its linked gap's evidence \
and use `corpus_delta` to state exactly what changes in that paper's actual \
mechanism. External neighbours help novelty checking but cannot replace this \
in-corpus mechanism anchor. Never prefix a field value with \"N/A\" or a similar \
placeholder; if a field genuinely does not apply to an idea, return an empty \
string \"\". \
Return ONLY JSON: {{\"ideas\":[{{...}} × {n_ideas}]}}, each idea with title/kind/\
linked_gap_id/corpus_anchor_id/corpus_delta/failure_cause/new_invariant/\
intervention_level/core_mechanism/\
novelty_claim/prior_art/falsifiable_prediction/why_not_AB. \
**kind MUST be exactly one of: methodology | analysis** \
(a new method/mechanism is \"methodology\"; a measurement or empirical study is \
\"analysis\") — follow the linked open_gap's kind_hint when unsure. \
Also give `retrieval_query`: 3-8 space-separated TERMS for finding similar \
papers (no punctuation, no asterisks, no full sentences) — it goes straight \
into a paper-search API, and a prose paragraph makes the search useless."
        )
    }
}

// ── Survey pure logic (lib/paper/survey.py) ───────────────────────────────

pub const PAPER_FANIN_MAX_TEXT_CHARS: usize = 6_000;
pub const PAPER_SURVEY_MAX_PAPERS: usize = 200;
pub const PAPER_SURVEY_WORKING_SET_PAPERS: usize = 20;
pub const PAPER_SURVEY_CONTEXT_CHARS: usize = 40_000;
pub const PAPER_SURVEY_EVIDENCE_SPAN_CHARS: usize = 700;
pub const PAPER_SURVEY_MAX_CLUSTERS: usize = 12;
pub const PAPER_SURVEY_MAX_GAPS: usize = 20;
pub const PAPER_SURVEY_MAX_IDS_PER_ENTRY: usize = 40;
pub const PAPER_SURVEY_MAX_MATRIX_ROWS: usize = 200;

pub fn survey_lang_key(lang: &str) -> String {
    let l = if lang.is_empty() { "en" } else { lang };
    format!("survey:{l}")
}

pub fn ensure_open_gap_ids(gap_map: &Value) -> Value {
    let Some(obj) = gap_map.as_object() else {
        return gap_map.clone();
    };
    let mut out = obj.clone();
    let rows = obj
        .get("open_gaps")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut claimed: HashSet<String> = HashSet::new();
    for row in &rows {
        if let Some(id_s) = row
            .as_object()
            .and_then(|o| o.get("id"))
            .and_then(Value::as_str)
        {
            let t = id_s.trim();
            if !t.is_empty() {
                claimed.insert(t.to_string());
            }
        }
    }

    let mut used: HashSet<String> = HashSet::new();
    let mut repaired: Vec<Value> = Vec::new();
    let mut generated: Vec<String> = Vec::new();
    let mut next_id: usize = 1;

    for row in rows {
        let Some(mut item) = row.as_object().cloned() else {
            continue;
        };
        let mut gap_id = item
            .get("id")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        if gap_id.is_empty() || used.contains(&gap_id) {
            loop {
                let cand = format!("gap_{next_id}");
                next_id += 1;
                if !claimed.contains(&cand) && !used.contains(&cand) {
                    gap_id = cand;
                    break;
                }
            }
            generated.push(gap_id.clone());
        }
        item.insert("id".into(), Value::String(gap_id.clone()));
        used.insert(gap_id);
        repaired.push(Value::Object(item));
    }

    out.insert("open_gaps".into(), Value::Array(repaired));
    if !generated.is_empty() {
        out.insert("generated_gap_ids".into(), json!(generated));
    }
    Value::Object(out)
}

fn survey_word_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[a-z0-9_-]{3,}").unwrap())
}

fn survey_cjk_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[\u{4e00}-\u{9fff}]+").unwrap())
}

fn survey_terms_for(value: &str) -> HashSet<String> {
    let lowered = value.to_lowercase();
    let mut tokens: HashSet<String> = survey_word_re()
        .find_iter(&lowered)
        .map(|m| m.as_str().to_string())
        .collect();
    for m in survey_cjk_re().find_iter(value) {
        let chars: Vec<char> = m.as_str().chars().collect();
        for w in chars.windows(2) {
            let mut bg = String::with_capacity(8);
            bg.push(w[0]);
            bg.push(w[1]);
            tokens.insert(bg);
        }
    }
    tokens
}

const CAUTION_TERMS: &[&str] = &[
    "however",
    "limitation",
    "limitations",
    "fails",
    "failure",
    "contrary",
    "unlike",
    "not",
    "然而",
    "局限",
    "失败",
    "不足",
    "限制",
    "相反",
];

pub fn survey_working_set(paper_inputs: &[Value], direction: &str) -> Vec<Value> {
    let terms = survey_terms_for(direction);
    let mut ranked: Vec<(usize, String, Value)> = Vec::new();

    for paper in paper_inputs.iter().take(PAPER_SURVEY_MAX_PAPERS) {
        let Some(p_obj) = paper.as_object() else {
            continue;
        };
        let raw_content = p_obj.get("content").and_then(Value::as_str).unwrap_or("");
        let text: String = raw_content
            .chars()
            .take(PAPER_FANIN_MAX_TEXT_CHARS)
            .collect();
        let text_len = text.chars().count();
        let mut spans: Vec<(usize, bool, usize, String)> = Vec::new();
        let mut start = 0usize;
        while start < text_len {
            let end = (start + PAPER_SURVEY_EVIDENCE_SPAN_CHARS).min(text_len);
            let quote = slice_chars(&text, start, end);
            let words = survey_terms_for(&quote);
            let score = terms.intersection(&words).count();
            let caution = CAUTION_TERMS.iter().any(|&cw| words.contains(cw));
            spans.push((score, caution, start, quote));
            start += PAPER_SURVEY_EVIDENCE_SPAN_CHARS;
        }
        if spans.is_empty() {
            continue;
        }

        // relevant = max(spans, key=(score, -start))
        let relevant = spans
            .iter()
            .max_by(|a, b| a.0.cmp(&b.0).then_with(|| b.2.cmp(&a.2)))
            .unwrap();
        // contrary = max(spans, key=(caution, score, -start))
        let contrary = spans
            .iter()
            .max_by(|a, b| {
                a.1.cmp(&b.1)
                    .then_with(|| a.0.cmp(&b.0))
                    .then_with(|| b.2.cmp(&a.2))
            })
            .unwrap();

        let mut chosen_map: BTreeMap<usize, &(usize, bool, usize, String)> = BTreeMap::new();
        chosen_map.insert(relevant.2, relevant);
        chosen_map.insert(contrary.2, contrary);
        let chosen: Vec<&(usize, bool, usize, String)> = chosen_map.into_values().collect();

        let mut hasher = Sha256::new();
        hasher.update(text.as_bytes());
        let snapshot = hex::encode(hasher.finalize());

        let arxiv_id = p_obj.get("arxiv_id").and_then(Value::as_str).unwrap_or("");
        let source = p_obj.get("source").and_then(Value::as_str).unwrap_or("");
        let paper_hash = p_obj
            .get("paper_hash")
            .and_then(Value::as_str)
            .unwrap_or("");
        let source_version = p_obj
            .get("source_version")
            .and_then(Value::as_str)
            .unwrap_or("");

        let cards: Vec<Value> = chosen
            .iter()
            .map(|s| {
                json!({
                    "arxiv_id": arxiv_id,
                    "source": source,
                    "paper_hash": paper_hash,
                    "source_version": source_version,
                    "snapshot_sha256": snapshot,
                    "start": s.2,
                    "end": s.2 + s.3.chars().count(),
                    "quote": s.3,
                    "verification": "snapshot_span_verified",
                    "entailment": "unverified",
                })
            })
            .collect();

        let mut item = p_obj.clone();
        item.insert("evidence_cards".into(), Value::Array(cards));
        let joined_content = chosen
            .iter()
            .map(|s| s.3.as_str())
            .collect::<Vec<_>>()
            .join("\n\n");
        item.insert("content".into(), Value::String(joined_content));

        let title = p_obj.get("title").and_then(Value::as_str).unwrap_or("");
        let title_score = terms.intersection(&survey_terms_for(title)).count();
        ranked.push((
            relevant.0 + title_score,
            arxiv_id.to_string(),
            Value::Object(item),
        ));
    }

    ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

    let mut selected: Vec<Value> = Vec::new();
    let mut remaining: usize = PAPER_SURVEY_CONTEXT_CHARS - 3000;
    for (_, _, item) in ranked {
        let cards = item.get("evidence_cards").unwrap_or(&Value::Null);
        let mut serialized = String::new();
        write_py_json_unsorted(cards, &mut serialized);
        let cost = serialized.chars().count() + 400;
        if cost > remaining {
            continue;
        }
        remaining -= cost;
        selected.push(item);
        if selected.len() >= PAPER_SURVEY_WORKING_SET_PAPERS {
            break;
        }
    }
    selected
}

fn is_truthy_json(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

pub fn normalize_gap(row: &Value) -> Value {
    let mut out = row.as_object().cloned().unwrap_or_default();
    let aliases: &[(&str, &[&str], bool)] = &[
        (
            "gap",
            &["scoped_claim", "claim", "description", "title"],
            false,
        ),
        ("why_open", &["rationale", "reason", "explanation"], false),
        (
            "closest_work",
            &["closest_prior_work", "related_work"],
            true,
        ),
        (
            "counterevidence",
            &["counter_evidence", "contradictions"],
            true,
        ),
        (
            "falsifier",
            &["falsification_test", "disconfirming_test"],
            false,
        ),
        ("unknowns", &["uncertainties"], true),
    ];
    for &(field, alts, is_list) in aliases {
        if !is_truthy_json(out.get(field)) {
            let found = alts
                .iter()
                .find_map(|&k| {
                    let v = out.get(k);
                    if is_truthy_json(v) {
                        v.cloned()
                    } else {
                        None
                    }
                })
                .unwrap_or_else(|| {
                    if is_list {
                        Value::Array(Vec::new())
                    } else {
                        Value::String(String::new())
                    }
                });
            out.insert(field.into(), found);
        }
    }
    if !out.contains_key("scoped_claim") {
        let gap_val = out
            .get("gap")
            .cloned()
            .unwrap_or_else(|| Value::String(String::new()));
        out.insert("scoped_claim".into(), gap_val);
    }
    out.insert("entailment".into(), Value::String("unverified".to_string()));
    out.insert("confidence".into(), Value::String("low".to_string()));
    out.insert("low_confidence".into(), Value::Bool(true));
    Value::Object(out)
}

pub fn survey_system_prompt(lang: &str) -> &'static str {
    if lang.starts_with("zh") {
        "你是一位资深研究员,正在为一个方向撰写**相关工作综述 + 空白地图**。\n\
基于给定的论文片段完成两件事；片段不等于全文，必要时用工具核对原文和反证:\n\
1) 一份结构化的中文综述 markdown:按主题聚类描述已有工作、它们的共同假设与局限;\
引用具体论文时用 `arXiv:<id>` 内联标注(id 必须来自给定库内论文);\n\
2) 综述之后,追加一个 ```json 代码块,严格符合 open_gaps schema(schema_version=1):\
clusters / method_matrix / open_gaps 三部分。**所有 papers/paper/evidence 里的 arxiv_id \
必须是上面给定库内论文的 id,不得编造库外论文。**\n\
method_matrix 是必填比较表：上面每篇库内论文至少一行，字段为 \
`paper/method/assumptions/evaluation_tasks/budget/limitation`，并按研究方向补充比较维度；\
未知字段标记 unknown，不得猜测；不能用空数组。用这张表逐论文\
说明为何每个 gap 仍然存在，而不是只做串行摘要。\n\
open_gaps 是待证伪的局部研究判断，不是学界无人研究的证明；每条必须有唯一字符串 \
id(如 gap_1)、gap、why_open、scoped_claim、closest_work、counterevidence、\
falsifier、unknowns 和 evidence(相关论文 id)。检索未命中不能证明新颖性。\
可用 web 工具交叉核对,但空白地图的 id 只能来自库内。"
    } else {
        "You are a senior researcher writing a **related-work survey + open-gap map** \
for a direction. The supplied excerpts are NOT full papers; use tools to inspect \
original passages and counterevidence when needed. Produce:\n\
1) a structured survey markdown: cluster prior work by theme, describe shared \
assumptions and limitations; cite specific papers inline as `arXiv:<id>` \
(ids MUST come from the given library papers);\n\
2) AFTER the survey, append one ```json code block strictly matching the open_gaps \
schema (schema_version=1): clusters / method_matrix / open_gaps. **Every arxiv_id in \
papers/paper/evidence MUST be an id of a given library paper — never invent papers \
outside the library.**\n\
method_matrix is a REQUIRED comparison table, with at least one row for EVERY given \
selected paper and these fields: `paper/method/assumptions/evaluation_tasks/budget/\
limitation`, plus domain-relevant comparison dimensions. Mark unknown values unknown. \
It may not be empty. Use it to explain, paper by paper, why each gap remains open \
rather than writing serial summaries.\n\
open_gaps are scoped falsifiable research claims, NOT proof that nobody has studied \
a topic. Each needs a unique string id (for example gap_1), gap, why_open, \
scoped_claim, closest_work, counterevidence, falsifier, unknowns and evidence \
(related library paper ids). Search absence does not prove novelty. \
Cross-check with web tools; the gap \
map's ids may only come from the library."
    }
}

pub fn extract_survey_ids(gap_map: &Value) -> Vec<String> {
    let mut ids: HashSet<String> = HashSet::new();
    let Some(obj) = gap_map.as_object() else {
        return Vec::new();
    };
    if let Some(clusters) = obj.get("clusters").and_then(Value::as_array) {
        for c in clusters.iter().take(PAPER_SURVEY_MAX_CLUSTERS) {
            if let Some(papers) = c
                .as_object()
                .and_then(|o| o.get("papers"))
                .and_then(Value::as_array)
            {
                for p in papers.iter().take(PAPER_SURVEY_MAX_IDS_PER_ENTRY) {
                    let nid = normalize_arxiv_id(p);
                    if !nid.is_empty() {
                        ids.insert(nid);
                    }
                }
            }
        }
    }
    if let Some(matrix) = obj.get("method_matrix").and_then(Value::as_array) {
        for m in matrix.iter().take(PAPER_SURVEY_MAX_MATRIX_ROWS) {
            if let Some(p) = m.as_object().and_then(|o| o.get("paper")) {
                let nid = normalize_arxiv_id(p);
                if !nid.is_empty() {
                    ids.insert(nid);
                }
            }
        }
    }
    if let Some(gaps) = obj.get("open_gaps").and_then(Value::as_array) {
        for g in gaps.iter().take(PAPER_SURVEY_MAX_GAPS) {
            if let Some(ev) = g
                .as_object()
                .and_then(|o| o.get("evidence"))
                .and_then(Value::as_array)
            {
                for e in ev.iter().take(PAPER_SURVEY_MAX_IDS_PER_ENTRY) {
                    let nid = normalize_arxiv_id(e);
                    if !nid.is_empty() {
                        ids.insert(nid);
                    }
                }
            }
        }
    }
    let mut out: Vec<String> = ids.into_iter().collect();
    out.sort();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_query_keeps_arxiv_dot_strips_stars() {
        let q = sanitize_retrieval_query(Some("KV *cache* (2502.09992). attention!"), 160);
        assert_eq!(q, "KV cache 2502.09992 attention");
    }

    #[test]
    fn split_identity_domain_separates_shared_domain() {
        let res = split_identity_domain(&[
            "predictive delta kv cache".into(),
            "quantum entanglement kv cache".into(),
        ]);
        assert_eq!(res[0]["identity"], json!(["predictive", "delta"]));
        assert_eq!(res[0]["domain"], json!(["kv", "cache"]));
    }

    #[test]
    fn video_slice_and_timeline_valid() {
        let beats = slice_abstract_beats(
            "# Title\n\nFirst sentence. Second sentence! Third sentence?",
            3,
            "en",
        );
        assert!(!beats.is_empty());
        let scenes = video_timeline(&beats, CHARS_PER_SECOND, MIN_SCENE_S, MAX_SCENE_S).unwrap();
        assert_eq!(scenes.len(), beats.len());
    }
}
