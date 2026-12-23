//! Video abstract beat slicing/budgeting/timeline, breakthrough ideation gates/prompts,
//! and multi-paper survey working-set/gap-map normalization.
//!
//! Replaces pure-domain logic from:
//! - `packages/tofu-paper/src`
//! - `packages/tofu-paper/src`
//! - `packages/tofu-paper/src`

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

// ── Video abstract (packages/tofu-paper/src) ──────────────────────────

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
        .expect("static regex")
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

// ── Ideate pure gates & prompts (packages/tofu-paper/src) ─────────────────────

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
        "consequence",
        "closest_work",
        "scoped_claim",
        "unknowns",
        "falsifier",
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
        let head = "你是一位 CCF-A 顶会（NeurIPS/ICML/ICLR/CVPR/ACL）资深领域主席兼先验查新检察官，正在严格判定一个研究 idea 是否具备主会 Oral/Spotlight 级机理创新，还是「A+B 缝合 / 换场景 / 阈值外挂 / 参数级增量」。\n\
**铁律：新颖性只能相对下面【检索到的近邻集合（含对抗检索与方法摘录）】判定，绝不允许被 idea 自报的 prior_art 或华丽术语糊弄。**\n\
请逐项核查：\n\
1. 对比 idea 的 core_mechanism / new_invariant 与最接近近邻的方法摘录：差异是**机理级 (mechanism-level：打破了整个领域共享的隐含假设，或建立了新的形式化不变量/算法机理)**，还是**参数级 (parameter-level：换数据集、换 backbone、两个已有模块拼接、加启发式损失/门控/阈值检测)**？凡属 parameter-level、A+B 拼接、或与近邻高重合未给出机理隔离的候选，novelty 轴最高只能给 2。\n\
2. 核查 formal_claim（理论/数学命题是否非平凡且可推导）与 distinguishing_ablation（是否设计了能正面推翻该机制的对照消融）。\n\
3. 若下方给出了【确定性重合度预警】，必须逐条回应其与最接近论文的实质差异。\n";
        let axes = "四轴打分(1-5 整数，严格拉开差距，5 分仅授予可冲顶会 Oral 的突破性机理)：\
novelty(相对检索近邻的机理新颖度)、falsifiability(预测与对照消融是否锋利可证伪)、\
mechanism_depth(是否给出严格因果/形式化机理而非步骤罗列)、value(指出具体决策及现有失败的后果，检索空白和预期引用量不能证明价值)。";
        let fmt = "只返回一个 JSON:{\"mechanism_delta\":\"mechanism-level|parameter-level\",\
\"closest_neighbor\":\"arxiv_id\",\"scores\":{\"novelty\":n,\"falsifiability\":n,\
\"mechanism_depth\":n,\"value\":n},\"justifications\":{轴:一句话},\"verdict\":\"一句话\"}";
        format!("{head}\n{axes}\n\n{fmt}")
    } else {
        let head = "You are a CCF-A (NeurIPS/ICML/ICLR/CVPR/ACL) Senior Area Chair and adversarial prior-art prosecutor judging whether a research idea has genuine Oral/Spotlight-level mechanism novelty or is an \"A+B stitch\", domain swap, threshold wrapper, or incremental tweak.\n\
**Iron rule: judge novelty ONLY against the RETRIEVED NEIGHBORS below (including adversarial hits and method excerpts) — do NOT let self-reported prior_art or buzzwords off the hook.**\n\
Audit rigorously:\n\
1. Compare the idea's core_mechanism and new_invariant against the CLOSEST neighbor's method excerpt: is the delta **mechanism-level (overturns a field-wide shared assumption or establishes a new formal invariant / algorithmic principle)** or **parameter-level (new dataset/backbone, two existing modules glued together, heuristic loss/gating/detector wrapper)**? Any parameter-level delta or A+B stitch CAPS the novelty axis at 2.\n\
2. Audit formal_claim (non-trivial mathematical/algorithmic guarantee or insight) and distinguishing_ablation (whether the control directly falsifies the claimed mechanism).\n\
3. If DETERMINISTIC OVERLAP WARNINGS appear below, explicitly verify whether the mechanism truly differs from those flagged papers.\n";
        let axes = "Score four axes (integers 1-5; reserve 5 for Oral-grade breakthroughs): novelty (mechanism novelty vs retrieved neighbors), falsifiability (sharp testable prediction & distinguishing ablation), mechanism_depth (rigorous causal/formal WHY, not just WHAT), value (identify whose decision changes and the consequence of the documented failure. Citation potential and retrieval silence are insufficient).";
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
                let method = m
                    .get("method_excerpt")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let limitations = m
                    .get("limitations_excerpt")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let venue = m.get("venue").and_then(Value::as_str).unwrap_or("");
                let year = m
                    .get("year")
                    .and_then(Value::as_i64)
                    .map(|y| y.to_string())
                    .unwrap_or_default();
                let cites = m.get("citation_count").and_then(Value::as_i64);
                let mut meta_parts = Vec::new();
                if !venue.trim().is_empty() {
                    meta_parts.push(venue.trim().to_string());
                }
                if !year.is_empty() {
                    meta_parts.push(year);
                }
                if let Some(c) = cites {
                    if c > 0 {
                        meta_parts.push(format!("{c} cites"));
                    }
                }
                let meta_tag = if meta_parts.is_empty() {
                    String::new()
                } else {
                    format!(" [{}]", meta_parts.join(", "))
                };
                let id_prefix = if aid.is_empty() {
                    "prior".to_string()
                } else {
                    format!("arXiv:{aid}")
                };
                if method.trim().is_empty() && limitations.trim().is_empty() {
                    neigh_lines.push(format!("- {id_prefix}{meta_tag}  {title}\n    {summary}"));
                } else {
                    let mut entry =
                        format!("- {id_prefix}{meta_tag}  {title}\n    abstract: {summary}");
                    if !method.trim().is_empty() {
                        entry.push_str(&format!("\n    method excerpt: {method}"));
                    }
                    if !limitations.trim().is_empty() {
                        entry.push_str(&format!("\n    limitations excerpt: {limitations}"));
                    }
                    neigh_lines.push(entry);
                }
            }
        }
    }
    let neighbors = if neigh_lines.is_empty() {
        "(retrieval returned nothing)".to_string()
    } else {
        neigh_lines.join("\n")
    };
    let overlap_block = prior_set
        .get("overlap_warnings")
        .and_then(Value::as_array)
        .filter(|arr| !arr.is_empty())
        .map(|arr| {
            let lines: Vec<String> = arr
                .iter()
                .filter_map(Value::as_str)
                .map(|w| format!("- {w}"))
                .collect();
            if lines.is_empty() {
                String::new()
            } else {
                format!(
                    "\n\n## DETERMINISTIC OVERLAP WARNINGS (audit carefully!)\n{}",
                    lines.join("\n")
                )
            }
        })
        .unwrap_or_default();
    let gap_txt = match gap {
        Some(g) if !g.is_null() && g.as_object().map(|m| !m.is_empty()).unwrap_or(false) => {
            compact_gaps(&json!({"open_gaps": [g]}))
        }
        _ => "(no linked gap)".to_string(),
    };
    let get_field = |k: &str| value_as_py_str(idea.as_object().and_then(|o| o.get(k)));
    let mut idea_txt = format!(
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
    for extra in [
        "discovery_operator",
        "shared_assumption_broken",
        "formal_claim",
        "distinguishing_ablation",
    ] {
        if let Some(s) = idea
            .as_object()
            .and_then(|o| o.get(extra))
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            idea_txt.push_str(&format!("\n{extra}: {s}"));
        }
    }
    format!(
        "## LINKED GAP\n{gap_txt}\n\n## RETRIEVED NEIGHBORS (the ONLY novelty basis)\n{neighbors}{overlap_block}\n\n## IDEA\n{idea_txt}"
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
    RE.get_or_init(|| Regex::new(r"\d{4}\.\d{4,5}(?:v\d+)?").expect("static regex"))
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
                    if let Some(only) = citations.into_iter().next() {
                        change(
                            &mut idea,
                            &mut records,
                            "corpus_anchor_id",
                            Value::String(only),
                            "unique explicit corpus_delta citation verified in linked gap",
                        );
                    }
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
            "你是一位屡获 CCF-A 顶会 Best Paper / Oral 的资深首席研究员，正在为一个方向提出 {n_ideas} 个**具备突破性机理创新**的研究 idea。\n\
铁律：每个 idea 必须 `linked_gap_id` 指向给定 open_gaps 里的一个真实 id —— \
**不许凭空发明问题**。`core_mechanism` 必须讲清「为什么 work」的因果与形式化机理（而非操作步骤）；\
`why_not_AB` 必须正面驳倒「这只是两个已有组件的拼接或换数据集」；`novelty_claim` 有证据时必须点名具体 arxiv_id。\n\
选题先看证据。failure_cause 写出谁在什么条件下做错了什么决策及其后果。删去不能改变预测的组件。distinguishing_ablation 必须给出同预算下最简单的竞争解释和两种解释预测相反的观测。明确写出哪些情形下方法不会获益。\n\
请显式从以下 5 种正交突破算子中分散选题（避免同质化，每个候选标明 `discovery_operator`）：\n\
1. `assumption_inversion`：识别全领域共享的隐含假设（参见下方的 Assumption Landscape），正面推翻它并展示被解锁的解空间。\n\
2. `exact_invariant`：用严格数学/算法不变量、守恒律或闭式等价替换领域里的启发式近似，消除根本误差源。\n\
3. `diagnostic_to_mechanism`：将实证中观测到的失败机理转化为改变状态转移的主动机制（representation/objective/architecture/algorithm/protocol），而非事后报警/阈值过滤。\n\
4. `falsifiable_separation`：针对两个看似等价的主流范式，设计一个能证明二者根本分离（含可推导定理或清晰反例）的新机理。\n\
5. `unifying_abstraction`：发现两个表面无关子领域的共享数学结构，用单一简洁原语统一并严格超越特化方法。\n\
先做一轮静默淘汰：凡是可概括成「已有指标/监测器/损失/模块 + 新场景」或「A+B 拼接」的候选立即替换掉。\n\
每个 idea 还必须从 linked gap 的 evidence 中选一个 `corpus_anchor_id`，并用 \
`corpus_delta` 说明对该论文真实机制改了哪一处；库外近邻只能辅助查新，不能替代语料锚点。\n\
字段值不要带 \"N/A\"/\"不适用\" 之类的占位前缀；某字段对该 idea 确实不适用时，直接给空字符串 \"\"。\n\
只返回 JSON:{{\"ideas\":[{{...}} × {n_ideas}]}}，每个 idea 必须包含：\
title / kind / linked_gap_id / corpus_anchor_id / corpus_delta / failure_cause / new_invariant / \
intervention_level / core_mechanism / novelty_claim / prior_art / falsifiable_prediction / why_not_AB / retrieval_query，\
另外必须提供 distinguishing_ablation。其余推荐字段为 discovery_operator（五选一）/ shared_assumption_broken / formal_claim（可检验的数学或算法命题与条件）/ \
distinguishing_ablation（将本机理与最接近基线清晰剥离的对照实验）/ adversarial_queries（2-3 条专门用来「试图证伪本 idea 新颖性」的英文检索词串）。\n\
**kind 只能是 methodology 或 analysis 两个值之一**（提出新方法/新机制写 methodology；做度量/实证分析写 analysis），可参考对应 open_gap 的 kind_hint。\n\
`retrieval_query` 必须是 3-8 个英文检索**术语**（空格分隔，不要标点/星号/整句）。"
        )
    } else {
        format!(
            "You are a CCF-A Best-Paper / Oral-winning principal investigator proposing {n_ideas} GENUINELY BREAKTHROUGH ideas for a direction.\n\
Iron rule: every idea MUST set `linked_gap_id` to a real id from the given open_gaps — do NOT invent your own problem. `core_mechanism` must explain WHY it works causally/formally (not a recipe); `why_not_AB` must refute why this is not two existing pieces glued together or a domain swap; `novelty_claim` must cite concrete arxiv_id anchors where supported.\n\
Choose consequential failures first. In failure_cause identify whose decision goes wrong, under what conditions and with what consequence. Delete components that leave the prediction unchanged. In distinguishing_ablation give the simplest competing explanation and an equal-budget test on which predictions diverge. State when gains should disappear.\n\
Spread candidates across these 5 orthogonal breakthrough operators (tag each with `discovery_operator`):\n\
1. `assumption_inversion`: identify a field-wide tacit assumption (see the Assumption Landscape below), invert it, and expose the previously unreachable regime.\n\
2. `exact_invariant`: replace a ubiquitous heuristic/approximation with a provable mathematical or algorithmic invariant that eliminates the root error mode.\n\
3. `diagnostic_to_mechanism`: turn a documented empirical failure cause into a proactive state-transition intervention (representation/objective/architecture/algorithm/protocol), NOT a post-hoc detector or threshold wrapper.\n\
4. `falsifiable_separation`: prove or demonstrate a sharp structural separation between two mechanisms previously treated as interchangeable.\n\
5. `unifying_abstraction`: uncover a shared mathematical structure across two disconnected lines of work and unify them with a strictly stronger single primitive.\n\
First run a silent rejection pass: immediately replace any candidate that can be summarized as \"an existing metric, monitor, loss, or module applied to a new setting\" or an \"A+B stitch\".\n\
Every idea must choose a `corpus_anchor_id` from its linked gap's evidence and use `corpus_delta` to state exactly what changes in that paper's actual mechanism. Never prefix a field value with \"N/A\" or a placeholder; if a field genuinely does not apply, return \"\".\n\
Return ONLY JSON: {{\"ideas\":[{{...}} × {n_ideas}]}}, each idea containing: \
title / kind / linked_gap_id / corpus_anchor_id / corpus_delta / failure_cause / new_invariant / \
intervention_level / core_mechanism / novelty_claim / prior_art / falsifiable_prediction / why_not_AB / retrieval_query, \
also require distinguishing_ablation. Recommended supporting fields include discovery_operator (one of the 5 above) / shared_assumption_broken / \
formal_claim (a crisp falsifiable mathematical or algorithmic proposition with assumptions) / \
distinguishing_ablation (the exact control isolating this mechanism from its closest baseline) / \
adversarial_queries (2-3 terse keyword strings designed specifically to TRY TO KILL this idea's novelty against prior art).\n\
**kind MUST be exactly one of: methodology | analysis** (follow the linked open_gap's kind_hint when unsure).\n\
`retrieval_query` MUST be 3-8 space-separated TERMS (no punctuation, no asterisks, no full sentences)."
        )
    }
}

// ── Survey pure logic (packages/tofu-paper/src) ───────────────────────────────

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
    RE.get_or_init(|| Regex::new(r"[a-z0-9_-]{3,}").expect("static regex"))
}

fn survey_cjk_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[\u{4e00}-\u{9fff}]+").expect("static regex"))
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
        let Some(relevant) = spans
            .iter()
            .max_by(|a, b| a.0.cmp(&b.0).then_with(|| b.2.cmp(&a.2)))
        else {
            continue;
        };
        // contrary = max(spans, key=(caution, score, -start))
        let Some(contrary) = spans.iter().max_by(|a, b| {
            a.1.cmp(&b.1)
                .then_with(|| a.0.cmp(&b.0))
                .then_with(|| b.2.cmp(&a.2))
        }) else {
            continue;
        };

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
`paper/method/assumptions/models_and_scales/evaluation_tasks/budget/limitation`，\
其中 `models_and_scales` 记录各同行论文实际使用的主干模型版本与参数规模，`evaluation_tasks` 记录具体数据集/基准及年份与基线；\
并按研究方向补充比较维度；未知字段标记 unknown，不得猜测；不能用空数组。用这张表逐论文\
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
selected paper and these fields: `paper/method/assumptions/models_and_scales/evaluation_tasks/\
budget/limitation`, where `models_and_scales` captures the exact backbone model versions and parameter scales peers actually evaluate and `evaluation_tasks` names exact benchmarks (with years) and baselines, plus domain-relevant comparison dimensions. Mark unknown values unknown. \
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

// ── Deep Pass 2: Ideate, Survey, and Video Abstract Pipeline Ops ──────────

pub const PAPER_FANIN_MAX_PAPERS: usize = 40;
pub const PAPER_SURVEY_MAX_GROUND_PROBES: usize = 20;
pub const MAX_SELF_REPORTED_PRIOR_ART: usize = 20;
pub const OPEN_GAPS_SCHEMA_VERSION: i64 = 1;

fn py_repr_str(s: &str) -> String {
    let has_single = s.contains('\'');
    let has_double = s.contains('"');
    let quote = if has_single && !has_double { '"' } else { '\'' };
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
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

fn py_float_str(val: f64) -> String {
    if val.fract() == 0.0 && val.is_finite() {
        format!("{val:.1}")
    } else {
        format!("{val}")
    }
}

fn dedup_norm_ids(values: &[Value]) -> Vec<String> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut out: Vec<String> = Vec::new();
    for v in values {
        let nid = normalize_arxiv_id(v);
        if !nid.is_empty() && seen.insert(nid.clone()) {
            out.push(nid);
        }
    }
    out
}

/// Op: `plan_novelty_retrieval_ladder`
pub fn plan_novelty_retrieval_ladder(payload: &Value) -> PaperResult<Value> {
    let idea = payload.get("idea").unwrap_or(&Value::Null);
    let k = payload
        .get("k")
        .and_then(Value::as_u64)
        .map(|u| u as usize)
        .unwrap_or(IDEATE_NOVELTY_RETRIEVAL_K);
    let max_results = k.max(IDEATE_NOVELTY_RETRIEVAL_K);

    let (terms, query_source) = build_retrieval_query(idea);
    let flat_terms: Vec<String> = sanitize_retrieval_query(Some(&terms), MAX_RETRIEVAL_QUERY_CHARS)
        .split_whitespace()
        .map(str::to_string)
        .collect();
    let flat_rung = json!({
        "identity_terms": flat_terms,
        "domain_terms": Value::Null,
        "field": "ti",
        "mode": "all",
    });

    let batch_terms: Vec<String> = payload
        .get("batch_terms")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();

    let mut attempts: Vec<Value> = vec![flat_rung.clone()];
    if !terms.is_empty() && !batch_terms.is_empty() {
        let mut combined = batch_terms;
        combined.push(terms.clone());
        let split = split_identity_domain(&combined);
        if let Some(legs) = split.last() {
            let ident = legs
                .get("identity")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let dom = legs
                .get("domain")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let mut ladder: Vec<Value> = Vec::new();
            if !ident.is_empty() && !dom.is_empty() {
                ladder.push(json!({
                    "identity_terms": ident,
                    "domain_terms": dom,
                    "field": "ti",
                    "mode": "fielded_t1",
                }));
                ladder.push(json!({
                    "identity_terms": legs.get("identity").cloned().unwrap_or_else(|| json!([])),
                    "domain_terms": legs.get("domain").cloned().unwrap_or_else(|| json!([])),
                    "field": "abs",
                    "mode": "fielded_t2",
                }));
            }
            if !dom.is_empty() {
                ladder.push(json!({
                    "identity_terms": [],
                    "domain_terms": dom,
                    "field": "ti",
                    "mode": "domain",
                }));
            }
            if !ladder.is_empty() {
                ladder.push(flat_rung);
                attempts = ladder;
            }
        }
    }

    let runnable_attempts: Vec<Value> = attempts
        .into_iter()
        .filter(|rung| {
            let has_ident = rung
                .get("identity_terms")
                .and_then(Value::as_array)
                .map(|a| !a.is_empty())
                .unwrap_or(false);
            let has_dom = rung
                .get("domain_terms")
                .and_then(Value::as_array)
                .map(|a| !a.is_empty())
                .unwrap_or(false);
            has_ident || has_dom
        })
        .collect();

    let excluded_ids = payload
        .get("excluded_ids")
        .and_then(Value::as_array)
        .map(|arr| dedup_norm_ids(arr))
        .unwrap_or_default();

    let self_reported_ids = idea
        .get("prior_art")
        .and_then(Value::as_array)
        .map(|arr| dedup_norm_ids(arr))
        .unwrap_or_default();

    Ok(json!({
        "terms": terms,
        "query_source": query_source,
        "attempts": runnable_attempts,
        "excluded_ids": excluded_ids,
        "self_reported_ids": self_reported_ids,
        "max_results": max_results,
    }))
}

/// Extract a bounded section excerpt from parsed paper text by locating the first
/// heading-like line matching any of `markers`. Returns `None` if no heading matches.
fn heading_section_excerpt(text: &str, markers: &[&str], max_chars: usize) -> Option<String> {
    let mut offset = 0usize;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim();
        let lowered = trimmed.to_lowercase();
        let is_heading = trimmed.len() <= 90
            && !trimmed.is_empty()
            && markers.iter().any(|marker| lowered.contains(marker))
            && trimmed.chars().filter(|c| c.is_alphabetic()).count() >= 3;
        if is_heading {
            return Some(slice_chars(&text[offset..], 0, max_chars));
        }
        offset += line.len();
    }
    None
}

/// Extract a bounded method-section excerpt from parsed paper text so novelty
/// judging compares mechanisms, not only abstracts. Prefers the first short
/// heading line mentioning method/approach/algorithm/proposal; falls back to
/// the head of the text (abstract + introduction region).
pub fn method_excerpt(text: &str, max_chars: usize) -> String {
    const MARKERS: &[&str] = &[
        "method",
        "approach",
        "algorithm",
        "proposed",
        "architecture",
        "framework",
        "formulation",
    ];
    heading_section_excerpt(text, MARKERS, max_chars)
        .unwrap_or_else(|| slice_chars(text, 0, max_chars))
}

/// Extract a bounded experiments/evaluation section excerpt from parsed paper text
/// so survey synthesis sees real benchmarks, baselines, and quantitative findings.
pub fn experiments_excerpt(text: &str, max_chars: usize) -> String {
    const MARKERS: &[&str] = &[
        "experiment",
        "evaluation",
        "empirical",
        "results",
        "benchmark",
        "ablation",
    ];
    heading_section_excerpt(text, MARKERS, max_chars).unwrap_or_default()
}

/// Extract a bounded limitations/discussion/conclusion excerpt from parsed paper
/// text so survey gap mining captures author-admitted failure regimes.
pub fn limitations_excerpt(text: &str, max_chars: usize) -> String {
    const MARKERS: &[&str] = &[
        "limitation",
        "discussion",
        "failure",
        "broader impact",
        "conclusion",
    ];
    heading_section_excerpt(text, MARKERS, max_chars).unwrap_or_default()
}

/// Extract a compact multi-section digest (abstract/intro, method, experiments,
/// limitations) from the full parsed PDF so deep field understanding is never
/// trapped inside only the first 6,000 characters.
pub fn extract_structured_paper_digest(text: &str, section_chars: usize) -> Value {
    json!({
        "abstract_intro": slice_chars(text, 0, section_chars),
        "method": method_excerpt(text, section_chars),
        "experiments": experiments_excerpt(text, section_chars),
        "limitations": limitations_excerpt(text, section_chars),
    })
}

/// Op: `finalize_novelty_prior_set`
pub fn finalize_novelty_prior_set(payload: &Value) -> PaperResult<Value> {
    let idea = payload.get("idea").unwrap_or(&Value::Null);
    let query_source = payload
        .get("query_source")
        .and_then(Value::as_str)
        .unwrap_or("fallback");
    let k = payload
        .get("k")
        .and_then(Value::as_u64)
        .map(|u| u as usize)
        .unwrap_or(IDEATE_NOVELTY_RETRIEVAL_K);

    let excluded_set: HashSet<String> = payload
        .get("excluded_ids")
        .and_then(Value::as_array)
        .map(|arr| dedup_norm_ids(arr).into_iter().collect())
        .unwrap_or_default();

    let rung_results = payload
        .get("rung_results")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    // Preserve insertion order for cross-domain inspiration like Python dict.
    let mut inspiration_order: Vec<String> = Vec::new();
    let mut inspiration_map: HashMap<String, Value> = HashMap::new();
    let mut query = String::new();
    let mut query_mode = "all".to_string();
    let mut retrieved: Vec<Value> = Vec::new();

    for rung in rung_results {
        let mode = rung.get("mode").and_then(Value::as_str).unwrap_or("all");
        let wire_query = rung
            .get("wire_query")
            .or_else(|| rung.get("query"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let papers = rung
            .get("papers")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);

        let mut normalized_rows: Vec<Value> = Vec::new();
        for h in papers.iter().take(k) {
            let aid = normalize_arxiv_id(h.get("arxiv_id").unwrap_or(&Value::Null));
            if aid.is_empty() {
                continue;
            }
            let title = h.get("title").and_then(Value::as_str).unwrap_or("");
            let summary = h.get("summary").and_then(Value::as_str).unwrap_or("");
            let method_excerpt = h
                .get("method_excerpt")
                .and_then(Value::as_str)
                .unwrap_or("");
            normalized_rows.push(json!({
                "arxiv_id": aid,
                "title": title,
                "summary": slice_chars(summary, 0, 1200),
                "method_excerpt": slice_chars(method_excerpt, 0, 1500),
            }));
        }

        let mut kept: Vec<Value> = Vec::new();
        for row in normalized_rows {
            let aid = row
                .get("arxiv_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if excluded_set.contains(&aid) {
                if !inspiration_map.contains_key(&aid) {
                    inspiration_order.push(aid.clone());
                }
                inspiration_map.insert(aid, row);
            } else {
                kept.push(row);
            }
        }
        query = wire_query.to_string();
        query_mode = mode.to_string();
        retrieved = kept;
        if !retrieved.is_empty() {
            break;
        }
    }

    let mut seen_ret: HashSet<String> = HashSet::new();
    let mut retrieved_ids: Vec<String> = Vec::new();
    for r in &retrieved {
        if let Some(aid) = r.get("arxiv_id").and_then(Value::as_str) {
            if seen_ret.insert(aid.to_string()) {
                retrieved_ids.push(aid.to_string());
            }
        }
    }

    let self_reported_ids = idea
        .get("prior_art")
        .and_then(Value::as_array)
        .map(|arr| dedup_norm_ids(arr))
        .unwrap_or_default();

    let cross_domain_inspiration: Vec<Value> = inspiration_order
        .into_iter()
        .filter_map(|aid| inspiration_map.remove(&aid))
        .collect();

    let basis = if retrieved_ids.is_empty() {
        "none"
    } else {
        "retrieved"
    };

    Ok(json!({
        "retrieved": retrieved,
        "retrieved_ids": retrieved_ids,
        "cross_domain_inspiration": cross_domain_inspiration,
        "self_reported_ids": self_reported_ids,
        "retrieval_query": query,
        "query_source": query_source,
        "query_mode": query_mode,
        "novelty_basis": basis,
    }))
}

/// Op: `build_ideate_generation_messages`
pub fn build_ideate_generation_messages(payload: &Value) -> PaperResult<Value> {
    let direction = payload
        .get("direction")
        .and_then(Value::as_str)
        .unwrap_or("");
    let open_gaps = payload.get("open_gaps").unwrap_or(&Value::Null);
    let reader_context = payload
        .get("reader_context")
        .and_then(Value::as_str)
        .unwrap_or("");
    let lang = payload.get("lang").and_then(Value::as_str).unwrap_or("en");
    let n_ideas = payload.get("n_ideas").and_then(Value::as_i64).unwrap_or(6);
    let date_anchor = payload
        .get("date_anchor")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| crate::prompts_and_report::date_anchor_clause(lang, None));

    let system = format!("{date_anchor}{}", ideate_system_prompt(lang, n_ideas));
    let gaps_json = compact_gaps(open_gaps);

    let mut parts: Vec<String> = vec![format!("## RESEARCH DIRECTION\n{direction}")];
    if let Some(rev) = payload.get("revision_context").filter(|v| !v.is_null()) {
        let mut rev_json = String::new();
        write_py_json_unsorted(rev, &mut rev_json);
        parts.push(format!(
            "## REVISION CONTEXT (feedback, not a replacement direction)\n\
             Address supported criticisms; do not invent evidence or assume prior \
             scores establish novelty. Preserve the research direction above. \
             Return exactly one candidate for EVERY previous accepted/rejected idea; \
             copy its idea_id unchanged. Do not invent, drop or merge lineage IDs. \
             An unchanged or refuted candidate must still be returned for the gate. \
             Do not copy scores, original_candidate, repair_records or nested history; \
             return only scientific fields plus idea_id.\n\
             {rev_json}"
        ));
    }
    if !reader_context.is_empty() {
        parts.push(reader_context.to_string());
    }
    parts.push(format!(
        "## OPEN GAPS (from the survey — every idea MUST link to one of these ids)\n{gaps_json}"
    ));

    let mut hasher = Sha256::new();
    hasher.update(direction.as_bytes());
    let digest = hex::encode(hasher.finalize());
    let task_id = format!("paper-ideate-{}", &digest[..16]);

    Ok(json!({
        "messages": [
            {"role": "system", "content": system},
            {"role": "user", "content": parts.join("\n\n---\n\n")},
        ],
        "task_id": task_id,
        "user_question": slice_chars(direction, 0, 300),
    }))
}

/// Op: `extract_raw_ideas_list`
pub fn extract_raw_ideas_list(payload: &Value) -> PaperResult<Value> {
    let parsed = payload.get("parsed").unwrap_or(&Value::Null);
    if let Some(obj) = parsed.as_object() {
        if let Some(ideas) = obj.get("ideas").and_then(Value::as_array) {
            return Ok(json!({"ideas": ideas, "found": true}));
        }
    }
    if let Some(arr) = parsed.as_array() {
        return Ok(json!({"ideas": arr, "found": true}));
    }
    Ok(json!({"ideas": [], "found": false}))
}

/// Op: `prepare_prior_art_candidates`
pub fn prepare_prior_art_candidates(payload: &Value) -> PaperResult<Value> {
    let idea = payload.get("idea").unwrap_or(&Value::Null);
    let max_self = payload
        .get("max_self_reported")
        .and_then(Value::as_u64)
        .map(|u| u as usize)
        .unwrap_or(MAX_SELF_REPORTED_PRIOR_ART);

    let raw_field = idea.get("prior_art");
    let mut invalid_shape = false;
    let raw_values: Vec<Value> = match raw_field {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(arr)) => arr.clone(),
        Some(other) => {
            if is_truthy_json(Some(other)) {
                invalid_shape = true;
            }
            Vec::new()
        }
    };

    let input_count = raw_values.len();
    let overflow = input_count.saturating_sub(max_self);
    let candidate_ids: Vec<String> = dedup_norm_ids(
        &raw_values
            .iter()
            .take(max_self)
            .cloned()
            .collect::<Vec<_>>(),
    );

    let mut patch = Map::new();
    if invalid_shape {
        patch.insert("prior_art_invalid_shape".to_string(), Value::Bool(true));
    }
    patch.insert("prior_art_input_count".to_string(), json!(input_count));
    if overflow > 0 {
        patch.insert("prior_art_truncated".to_string(), json!(overflow));
    }

    if let Some(title_map) = payload.get("title_map").and_then(Value::as_object) {
        let mut grounded: Vec<String> = Vec::new();
        let mut dropped: usize = 0;
        for aid in &candidate_ids {
            let has_title = title_map
                .get(aid)
                .map(|v| is_truthy_json(Some(v)))
                .unwrap_or(false);
            if has_title {
                grounded.push(aid.clone());
            } else {
                dropped += 1;
            }
        }
        patch.insert("prior_art".to_string(), json!(grounded));
        return Ok(json!({
            "candidate_ids": candidate_ids,
            "grounded": grounded,
            "dropped": dropped,
            "input_count": input_count,
            "invalid_shape": invalid_shape,
            "overflow": overflow,
            "idea_patch": Value::Object(patch),
        }));
    }

    Ok(json!({
        "candidate_ids": candidate_ids,
        "input_count": input_count,
        "invalid_shape": invalid_shape,
        "overflow": overflow,
        "idea_patch": Value::Object(patch),
    }))
}

/// Op: `prepare_ideate_candidates_batch`
pub fn prepare_ideate_candidates_batch(payload: &Value) -> PaperResult<Value> {
    let raw_result = payload
        .get("raw_result")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let open_gaps = payload.get("open_gaps").unwrap_or(&Value::Null);
    let n_ideas = payload
        .get("n_ideas")
        .and_then(Value::as_u64)
        .map(|u| u as usize)
        .unwrap_or(6);
    let offered_ideas = payload
        .get("offered_ideas")
        .and_then(Value::as_u64)
        .map(|u| u as usize)
        .unwrap_or(raw_result.len());

    let raw: &[Value] = &raw_result[..raw_result.len().min(n_ideas)];
    let overflow_slice: &[Value] = if raw_result.len() > n_ideas {
        &raw_result[n_ideas..raw_result.len().min(n_ideas + 12)]
    } else {
        &[]
    };

    let mut overflow_audit: Vec<Value> = Vec::with_capacity(overflow_slice.len());
    for row in overflow_slice {
        let mut repaired = repair_candidate(row, open_gaps);
        if let Some(obj) = repaired.as_object_mut() {
            obj.insert(
                "reject_stage".to_string(),
                Value::String("budget".to_string()),
            );
            obj.insert(
                "reject_reason".to_string(),
                Value::String("candidate exceeds requested judging budget".to_string()),
            );
        }
        overflow_audit.push(repaired);
    }

    let truncated_ideas = offered_ideas.saturating_sub(raw.len());

    let mut batch_terms: Vec<String> = Vec::new();
    for item in raw {
        if item.is_object() {
            let (t, _) = build_retrieval_query(item);
            if !t.is_empty() {
                batch_terms.push(t);
            }
        }
    }

    let valid_gaps = valid_gap_ids(open_gaps);
    let excluded_vec = excluded_corpus_ids(open_gaps);
    let excluded_set: HashSet<String> = excluded_vec.iter().cloned().collect();

    let mut rejected_indexed: Vec<Value> = Vec::new();
    let mut survivors: Vec<Value> = Vec::new();

    for (raw_index, raw_idea) in raw.iter().enumerate() {
        let mut idea = repair_candidate(raw_idea, open_gaps);
        if let Some(reason) = structural_gate(&idea, &valid_gaps) {
            if let Some(obj) = idea.as_object_mut() {
                obj.insert(
                    "reject_stage".to_string(),
                    Value::String("structural".to_string()),
                );
                obj.insert("reject_reason".to_string(), Value::String(reason));
            }
            rejected_indexed.push(json!({"raw_index": raw_index, "record": idea}));
            continue;
        }

        let linked_gid = idea
            .get("linked_gap_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let gap = gap_by_id(open_gaps, &linked_gid).cloned();
        let evidence_ids: HashSet<String> = gap
            .as_ref()
            .and_then(|g| g.get("evidence"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .map(normalize_arxiv_id)
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        let anchor_id = normalize_arxiv_id(idea.get("corpus_anchor_id").unwrap_or(&Value::Null));

        if (!evidence_ids.is_empty() && !evidence_ids.contains(&anchor_id))
            || excluded_set.contains(&anchor_id)
        {
            let reason = format!(
                "corpus_anchor_id {} is not evidence for linked gap {}",
                py_repr_str(&anchor_id),
                py_repr_str(&linked_gid),
            );
            if let Some(obj) = idea.as_object_mut() {
                obj.insert(
                    "reject_stage".to_string(),
                    Value::String("structural".to_string()),
                );
                obj.insert("reject_reason".to_string(), Value::String(reason));
            }
            rejected_indexed.push(json!({"raw_index": raw_index, "record": idea}));
            continue;
        }

        if let Some(obj) = idea.as_object_mut() {
            obj.insert("corpus_anchor_id".to_string(), Value::String(anchor_id));
        }
        survivors.push(json!({
            "raw_index": raw_index,
            "idea": idea,
            "gap": gap.unwrap_or(Value::Null),
        }));
    }

    Ok(json!({
        "raw_count": raw.len(),
        "offered_ideas": offered_ideas,
        "truncated_ideas": truncated_ideas,
        "batch_terms": batch_terms,
        "excluded_ids": excluded_vec,
        "overflow_audit": overflow_audit,
        "rejected_indexed": rejected_indexed,
        "survivors": survivors,
    }))
}

/// Op: `settle_ideate_verdicts`
pub fn settle_ideate_verdicts(payload: &Value) -> PaperResult<Value> {
    let direction = payload
        .get("direction")
        .and_then(Value::as_str)
        .unwrap_or("");
    let lang = payload.get("lang").and_then(Value::as_str).unwrap_or("en");
    let thr = payload
        .get("threshold")
        .and_then(Value::as_f64)
        .unwrap_or(IDEATE_GATE_THRESHOLD);
    let raw_count = payload
        .get("raw_count")
        .and_then(Value::as_u64)
        .map(|u| u as usize)
        .unwrap_or(0);
    let truncated_ideas = payload
        .get("truncated_ideas")
        .and_then(Value::as_u64)
        .map(|u| u as usize)
        .unwrap_or(0);
    let overflow_audit = payload
        .get("overflow_audit")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let usage = payload.get("usage").cloned().unwrap_or_else(|| json!({}));

    let mut accepted_indexed: Vec<(usize, Value)> = Vec::new();
    let mut rejected_indexed: Vec<(usize, Value)> = Vec::new();

    if let Some(prior_rej) = payload.get("rejected_indexed").and_then(Value::as_array) {
        for entry in prior_rej {
            let idx = entry
                .get("raw_index")
                .and_then(Value::as_u64)
                .map(|u| u as usize)
                .unwrap_or(0);
            let rec = entry.get("record").cloned().unwrap_or_else(|| json!({}));
            rejected_indexed.push((idx, rec));
        }
    }

    let prepared_verdicts = payload
        .get("prepared_verdicts")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    for item in prepared_verdicts {
        let raw_index = item
            .get("raw_index")
            .and_then(Value::as_u64)
            .map(|u| u as usize)
            .unwrap_or(0);
        let idea_map = item
            .get("idea")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let prior_set = item.get("prior_set").unwrap_or(&Value::Null);
        let gap = item.get("gap").filter(|v| !v.is_null());
        let dropped = item
            .get("prior_art_dropped")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let verdict_opt = item.get("verdict").filter(|v| v.is_object());

        let retrieved_ids = prior_set
            .get("retrieved_ids")
            .cloned()
            .unwrap_or_else(|| json!([]));
        let self_reported_ids = prior_set
            .get("self_reported_ids")
            .cloned()
            .unwrap_or_else(|| json!([]));
        let novelty_basis = prior_set
            .get("novelty_basis")
            .and_then(Value::as_str)
            .unwrap_or("none");
        let retrieval_query = prior_set
            .get("retrieval_query")
            .and_then(Value::as_str)
            .unwrap_or("");
        let query_source = prior_set
            .get("query_source")
            .and_then(Value::as_str)
            .unwrap_or("");
        let query_mode = prior_set
            .get("query_mode")
            .and_then(Value::as_str)
            .unwrap_or("all");

        let Some(verdict_val) = verdict_opt else {
            let mut rec = idea_map;
            rec.insert(
                "reject_stage".to_string(),
                Value::String("rubric".to_string()),
            );
            rec.insert(
                "reject_reason".to_string(),
                Value::String("judge failed/unparseable".to_string()),
            );
            rec.insert("retrieved_ids".to_string(), retrieved_ids);
            rec.insert("self_reported_ids".to_string(), self_reported_ids);
            rec.insert(
                "novelty_basis".to_string(),
                Value::String(novelty_basis.to_string()),
            );
            rec.insert(
                "query_mode".to_string(),
                Value::String(query_mode.to_string()),
            );
            rejected_indexed.push((raw_index, Value::Object(rec)));
            continue;
        };

        let mut verdict_map = verdict_val.as_object().cloned().unwrap_or_default();

        if novelty_basis == "none" {
            let mut rec = idea_map;
            for (k, v) in verdict_map {
                rec.insert(k, v);
            }
            rec.insert(
                "reject_stage".to_string(),
                Value::String("novelty_basis".to_string()),
            );
            rec.insert(
                "reject_reason".to_string(),
                Value::String(format!(
                    "retrieval produced no neighbours (query={}, source={query_source}) — novelty could not be judged against any prior art",
                    py_repr_str(retrieval_query)
                )),
            );
            rec.insert("retrieved_ids".to_string(), json!([]));
            rec.insert("self_reported_ids".to_string(), self_reported_ids);
            rec.insert(
                "novelty_basis".to_string(),
                Value::String("none".to_string()),
            );
            rec.insert(
                "retrieval_query".to_string(),
                Value::String(retrieval_query.to_string()),
            );
            rejected_indexed.push((raw_index, Value::Object(rec)));
            continue;
        }

        let closest_norm =
            normalize_arxiv_id(verdict_map.get("closest_neighbor").unwrap_or(&Value::Null));
        let in_retrieved = retrieved_ids
            .as_array()
            .map(|arr| {
                arr.iter()
                    .any(|x| x.as_str().map(|s| s == closest_norm).unwrap_or(false))
            })
            .unwrap_or(false);

        if !in_retrieved {
            let mut rec = idea_map;
            for (k, v) in verdict_map {
                rec.insert(k, v);
            }
            rec.insert(
                "reject_stage".to_string(),
                Value::String("novelty_basis".to_string()),
            );
            rec.insert(
                "reject_reason".to_string(),
                Value::String("closest_neighbor is not in the direct retrieved basis".to_string()),
            );
            rec.insert("retrieved_ids".to_string(), retrieved_ids);
            rec.insert("self_reported_ids".to_string(), self_reported_ids);
            rec.insert(
                "retrieval_query".to_string(),
                Value::String(retrieval_query.to_string()),
            );
            rec.insert(
                "query_source".to_string(),
                Value::String(query_source.to_string()),
            );
            rec.insert(
                "query_mode".to_string(),
                Value::String(query_mode.to_string()),
            );
            rec.insert(
                "novelty_basis".to_string(),
                Value::String(novelty_basis.to_string()),
            );
            rejected_indexed.push((raw_index, Value::Object(rec)));
            continue;
        }

        let linked_low_conf = gap
            .and_then(|g| g.get("low_confidence"))
            .map(|v| is_truthy_json(Some(v)))
            .unwrap_or(false);

        if linked_low_conf {
            if let Some(scores_obj) = verdict_map.get_mut("scores").and_then(Value::as_object_mut) {
                let cur_val = scores_obj.get("value").and_then(Value::as_i64).unwrap_or(0);
                if cur_val > 1 {
                    scores_obj.insert("value".to_string(), json!(cur_val - 1));
                    let sum: f64 = scores_obj.values().filter_map(Value::as_f64).sum();
                    let cnt = scores_obj.len().max(1) as f64;
                    let new_overall = py_round_digits(sum / cnt, 2);
                    verdict_map.insert("overall".to_string(), json!(new_overall));
                }
            }
        }

        let overall = verdict_map
            .get("overall")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);

        let mut record = idea_map;
        for (k, v) in verdict_map {
            record.insert(k, v);
        }
        record.insert("retrieved_ids".to_string(), retrieved_ids);
        record.insert("self_reported_ids".to_string(), self_reported_ids);
        record.insert(
            "novelty_basis".to_string(),
            Value::String(novelty_basis.to_string()),
        );
        record.insert(
            "retrieval_query".to_string(),
            Value::String(retrieval_query.to_string()),
        );
        record.insert(
            "query_source".to_string(),
            Value::String(query_source.to_string()),
        );
        record.insert(
            "query_mode".to_string(),
            Value::String(query_mode.to_string()),
        );
        record.insert("prior_art_dropped".to_string(), json!(dropped));
        record.insert(
            "linked_gap_low_confidence".to_string(),
            Value::Bool(linked_low_conf),
        );

        if overall >= thr {
            accepted_indexed.push((raw_index, Value::Object(record)));
        } else {
            record.insert(
                "reject_stage".to_string(),
                Value::String("rubric".to_string()),
            );
            record.insert(
                "reject_reason".to_string(),
                Value::String(format!(
                    "overall {overall:.2} < threshold {}",
                    py_float_str(thr)
                )),
            );
            rejected_indexed.push((raw_index, Value::Object(record)));
        }
    }

    accepted_indexed.sort_by_key(|(idx, _)| *idx);
    rejected_indexed.sort_by_key(|(idx, _)| *idx);

    let mut all_indexed: Vec<(usize, Value)> =
        Vec::with_capacity(accepted_indexed.len() + rejected_indexed.len());
    all_indexed.extend(accepted_indexed.iter().cloned());
    all_indexed.extend(rejected_indexed.iter().cloned());
    all_indexed.sort_by_key(|(idx, _)| *idx);

    let accepted: Vec<Value> = accepted_indexed.into_iter().map(|(_, r)| r).collect();
    let rejected: Vec<Value> = rejected_indexed.into_iter().map(|(_, r)| r).collect();
    let mut candidate_audit: Vec<Value> = all_indexed.into_iter().map(|(_, r)| r).collect();
    candidate_audit.extend(overflow_audit);

    let structural: Vec<&Value> = rejected
        .iter()
        .filter(|r| r.get("reject_stage").and_then(Value::as_str) == Some("structural"))
        .collect();

    let gate_reached = if !accepted.is_empty() {
        "accepted"
    } else if raw_count > 0 && structural.len() == raw_count {
        "structural"
    } else if !rejected.is_empty() {
        "rubric"
    } else {
        "none"
    };

    let mut out = Map::new();
    out.insert("ok".to_string(), Value::Bool(true));
    out.insert(
        "direction".to_string(),
        Value::String(direction.to_string()),
    );
    out.insert("lang".to_string(), Value::String(lang.to_string()));
    out.insert("accepted".to_string(), Value::Array(accepted.clone()));
    out.insert("rejected".to_string(), Value::Array(rejected.clone()));
    out.insert("threshold".to_string(), json!(thr));
    out.insert("usage".to_string(), usage);
    out.insert("error".to_string(), Value::String(String::new()));
    out.insert("candidate_audit".to_string(), Value::Array(candidate_audit));
    if truncated_ideas > 0 {
        out.insert("generated_truncated".to_string(), json!(truncated_ideas));
    }
    out.insert(
        "gate_reached".to_string(),
        Value::String(gate_reached.to_string()),
    );

    if raw_count > 0 && accepted.is_empty() && structural.len() == raw_count {
        let mut order: Vec<String> = Vec::new();
        let mut counts: HashMap<String, usize> = HashMap::new();
        for r in &structural {
            let reason = r
                .get("reject_reason")
                .and_then(Value::as_str)
                .unwrap_or("")
                .split('(')
                .next()
                .unwrap_or("")
                .trim()
                .to_string();
            if !counts.contains_key(&reason) {
                order.push(reason.clone());
            }
            *counts.entry(reason).or_insert(0) += 1;
        }
        let mut best_reason = String::new();
        let mut best_count = 0usize;
        for key in order {
            let c = counts[&key];
            if c > best_count {
                best_count = c;
                best_reason = key;
            }
        }
        out.insert("degraded".to_string(), Value::Bool(true));
        out.insert(
            "degraded_reason".to_string(),
            Value::String(format!(
                "structural gate rejected ALL {raw_count} generated idea(s) — the novelty \
                 retrieval and rubric never ran; dominant reason ({best_count}/{}): {best_reason}",
                structural.len()
            )),
        );
    }

    Ok(Value::Object(out))
}

// ── Deep Pass 2: Survey Pipeline Ops ──────────────────────────────────────

/// Op: `normalize_survey_id_batch`
pub fn normalize_survey_id_batch(payload: &Value) -> PaperResult<Value> {
    let raw_max_papers = payload
        .get("max_papers")
        .and_then(Value::as_i64)
        .unwrap_or(PAPER_SURVEY_MAX_PAPERS as i64);
    let raw_per_paper = payload
        .get("per_paper_chars")
        .and_then(Value::as_i64)
        .unwrap_or(PAPER_FANIN_MAX_TEXT_CHARS as i64);
    let chunk_size = payload
        .get("chunk_size")
        .and_then(Value::as_u64)
        .map(|u| u as usize)
        .unwrap_or(PAPER_FANIN_MAX_PAPERS)
        .max(1);

    let paper_limit = raw_max_papers.clamp(1, PAPER_SURVEY_MAX_PAPERS as i64) as usize;
    let content_limit = raw_per_paper.clamp(1, PAPER_FANIN_MAX_TEXT_CHARS as i64) as usize;

    let arxiv_ids = payload
        .get("arxiv_ids")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let mut requested_ids: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for (index, raw) in arxiv_ids.iter().enumerate() {
        if index >= paper_limit {
            break;
        }
        let normalized = normalize_arxiv_id(raw);
        if normalized.is_empty() || !seen.insert(normalized.clone()) {
            continue;
        }
        requested_ids.push(normalized);
        if requested_ids.len() >= paper_limit {
            break;
        }
    }

    let chunks: Vec<Vec<String>> = requested_ids
        .chunks(chunk_size)
        .map(|c| c.to_vec())
        .collect();

    Ok(json!({
        "paper_limit": paper_limit,
        "content_limit": content_limit,
        "requested_ids": requested_ids,
        "chunks": chunks,
    }))
}

/// Op: `shape_survey_paper_inputs`
pub fn shape_survey_paper_inputs(payload: &Value) -> PaperResult<Value> {
    let requested_ids = payload
        .get("requested_ids")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let entries = payload
        .get("entries")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let paper_limit = payload
        .get("paper_limit")
        .and_then(Value::as_u64)
        .map(|u| u as usize)
        .unwrap_or(PAPER_SURVEY_MAX_PAPERS);
    let content_limit = payload
        .get("content_limit")
        .and_then(Value::as_u64)
        .map(|u| u as usize)
        .unwrap_or(PAPER_FANIN_MAX_TEXT_CHARS);

    let mut by_id: HashMap<String, &Value> = HashMap::new();
    for entry in entries {
        let aid = normalize_arxiv_id(entry.get("arxiv_id").unwrap_or(&Value::Null));
        let text = entry
            .get("parsed_text")
            .and_then(Value::as_str)
            .unwrap_or("");
        if !aid.is_empty() && !text.is_empty() {
            by_id.entry(aid).or_insert(entry);
        }
    }

    let mut output: Vec<Value> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for raw in requested_ids {
        let normalized = normalize_arxiv_id(raw);
        if normalized.is_empty() || !seen.insert(normalized.clone()) {
            continue;
        }
        if output.len() >= paper_limit {
            break;
        }
        let Some(entry) = by_id.get(&normalized) else {
            continue;
        };
        let content = entry
            .get("parsed_text")
            .and_then(Value::as_str)
            .unwrap_or("");
        if content.trim().is_empty() {
            continue;
        }
        let raw_title = entry.get("title").and_then(Value::as_str).unwrap_or("");
        let title = if raw_title.is_empty() {
            format!("arXiv:{normalized}")
        } else {
            raw_title.to_string()
        };
        output.push(json!({
            "arxiv_id": normalized,
            "paper_hash": entry.get("paper_hash").and_then(Value::as_str).unwrap_or(""),
            "source_version": entry.get("arxiv_id").and_then(Value::as_str).unwrap_or(""),
            "parser_version": entry.get("parser_version").and_then(Value::as_str).unwrap_or(""),
            "source_total_chars": entry.get("parsed_text_length").and_then(Value::as_i64).unwrap_or(0),
            "title": title,
            "source": "parsed_text",
            "content": slice_chars(content, 0, content_limit),
        }));
    }

    let parsed_text_count = output.len();
    Ok(json!({
        "inputs": output,
        "report_count": 0,
        "parsed_text_count": parsed_text_count,
    }))
}

/// Op: `plan_survey_ground_probes`
pub fn plan_survey_ground_probes(payload: &Value) -> PaperResult<Value> {
    let gap_map = payload.get("gap_map").unwrap_or(&Value::Null);
    let max_probes = payload
        .get("max_probes")
        .and_then(Value::as_u64)
        .map(|u| u as usize)
        .unwrap_or(PAPER_SURVEY_MAX_GROUND_PROBES);
    let lib_set: HashSet<String> = payload
        .get("lib_ids")
        .and_then(Value::as_array)
        .map(|arr| dedup_norm_ids(arr).into_iter().collect())
        .unwrap_or_default();

    let all_ids = extract_survey_ids(gap_map);
    let candidates: Vec<String> = all_ids
        .iter()
        .filter(|id| !lib_set.contains(id.as_str()))
        .take(max_probes)
        .cloned()
        .collect();

    Ok(json!({
        "candidates": candidates,
        "all_survey_ids": all_ids,
    }))
}

struct SurveyGroundState {
    probes: usize,
    probes_suppressed: usize,
    references_truncated: usize,
    max_ground_probes: usize,
    max_ids_per_entry: usize,
}

fn tier_survey_ids(
    id_list: Option<&Value>,
    lib_ids: &HashSet<String>,
    stripped: &mut Vec<String>,
    tiers: &mut HashMap<String, &'static str>,
    ground_results: &HashMap<String, bool>,
    ground_cache: &mut HashMap<String, bool>,
    state: &mut SurveyGroundState,
) -> Vec<String> {
    let Some(arr) = id_list.and_then(Value::as_array) else {
        return Vec::new();
    };
    if arr.len() > state.max_ids_per_entry {
        state.references_truncated += arr.len() - state.max_ids_per_entry;
    }
    let mut kept: Vec<String> = Vec::new();
    for raw in arr.iter().take(state.max_ids_per_entry) {
        let nid = normalize_arxiv_id(raw);
        if nid.is_empty() {
            if raw.is_object() {
                let mut repr = String::new();
                write_py_json_unsorted(raw, &mut repr);
                stripped.push(slice_chars(&repr, 0, 80));
            }
            continue;
        }
        if lib_ids.contains(&nid) {
            kept.push(nid.clone());
            tiers.insert(nid, "library");
            continue;
        }
        if !ground_cache.contains_key(&nid) {
            if state.probes >= state.max_ground_probes {
                state.probes_suppressed += 1;
                ground_cache.insert(nid.clone(), false);
            } else {
                state.probes += 1;
                let ok = ground_results.get(&nid).copied().unwrap_or(false);
                ground_cache.insert(nid.clone(), ok);
            }
        }
        if ground_cache.get(&nid).copied().unwrap_or(false) {
            kept.push(nid.clone());
            tiers.insert(nid, "grounded");
        } else {
            stripped.push(nid);
        }
    }
    kept
}

/// Op: `verify_gap_map_against_library`
pub fn verify_gap_map_against_library(payload: &Value) -> PaperResult<Value> {
    let gap_map = payload.get("gap_map").unwrap_or(&Value::Null);
    if !gap_map.is_object() {
        return Ok(json!({
            "gap_map": {
                "schema_version": OPEN_GAPS_SCHEMA_VERSION,
                "clusters": [],
                "method_matrix": [],
                "open_gaps": [],
                "stripped_ids": [],
                "missing_ids": [],
            },
            "dropped_gaps": 0,
        }));
    }

    let max_clusters = payload
        .get("max_clusters")
        .and_then(Value::as_u64)
        .map(|u| u as usize)
        .unwrap_or(PAPER_SURVEY_MAX_CLUSTERS);
    let max_matrix_rows = payload
        .get("max_matrix_rows")
        .and_then(Value::as_u64)
        .map(|u| u as usize)
        .unwrap_or(PAPER_SURVEY_MAX_MATRIX_ROWS);
    let max_gaps = payload
        .get("max_gaps")
        .and_then(Value::as_u64)
        .map(|u| u as usize)
        .unwrap_or(PAPER_SURVEY_MAX_GAPS);
    let max_ids_per_entry = payload
        .get("max_ids_per_entry")
        .and_then(Value::as_u64)
        .map(|u| u as usize)
        .unwrap_or(PAPER_SURVEY_MAX_IDS_PER_ENTRY);
    let max_ground_probes = payload
        .get("max_ground_probes")
        .and_then(Value::as_u64)
        .map(|u| u as usize)
        .unwrap_or(PAPER_SURVEY_MAX_GROUND_PROBES);

    let lib_ids: HashSet<String> = payload
        .get("lib_ids")
        .and_then(Value::as_array)
        .map(|arr| dedup_norm_ids(arr).into_iter().collect())
        .unwrap_or_default();

    let mut ground_results: HashMap<String, bool> = HashMap::new();
    if let Some(gr) = payload.get("ground_results").and_then(Value::as_object) {
        for (k, v) in gr {
            let nk = normalize_arxiv_id(&Value::String(k.clone()));
            let key = if nk.is_empty() { k.clone() } else { nk };
            ground_results.insert(key, is_truthy_json(Some(v)));
        }
    }

    let batch_mode = payload
        .get("batch_mode")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let ground_batches = payload
        .get("ground_batches")
        .and_then(Value::as_u64)
        .map(|u| u as usize)
        .unwrap_or(0);
    let initial_probes = payload
        .get("initial_probes")
        .and_then(Value::as_u64)
        .map(|u| u as usize)
        .unwrap_or(0);

    let mut ground_cache: HashMap<String, bool> = if batch_mode {
        ground_results.clone()
    } else {
        HashMap::new()
    };

    let mut state = SurveyGroundState {
        probes: initial_probes,
        probes_suppressed: 0,
        references_truncated: 0,
        max_ground_probes,
        max_ids_per_entry,
    };

    let mut out = gap_map.as_object().cloned().unwrap_or_default();
    out.insert(
        "schema_version".to_string(),
        json!(OPEN_GAPS_SCHEMA_VERSION),
    );

    let mut stripped: Vec<String> = Vec::new();
    let mut all_tiers: HashMap<String, &'static str> = HashMap::new();

    // clusters
    let cluster_rows = gap_map
        .get("clusters")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut clusters: Vec<Value> = Vec::new();
    for c in cluster_rows.iter().take(max_clusters) {
        let Some(c_obj) = c.as_object() else {
            continue;
        };
        let mut c2 = c_obj.clone();
        let kept = tier_survey_ids(
            c_obj.get("papers"),
            &lib_ids,
            &mut stripped,
            &mut all_tiers,
            &ground_results,
            &mut ground_cache,
            &mut state,
        );
        c2.insert("papers".to_string(), json!(kept));
        clusters.push(Value::Object(c2));
    }
    out.insert("clusters".to_string(), Value::Array(clusters));

    // method_matrix
    let matrix_rows = gap_map
        .get("method_matrix")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut matrix: Vec<Value> = Vec::new();
    for m in matrix_rows.iter().take(max_matrix_rows) {
        let Some(m_obj) = m.as_object() else {
            continue;
        };
        let one = Value::Array(vec![m_obj.get("paper").cloned().unwrap_or(Value::Null)]);
        let kept = tier_survey_ids(
            Some(&one),
            &lib_ids,
            &mut stripped,
            &mut all_tiers,
            &ground_results,
            &mut ground_cache,
            &mut state,
        );
        if let Some(first) = kept.first() {
            let mut m2 = m_obj.clone();
            m2.insert("paper".to_string(), Value::String(first.clone()));
            matrix.push(Value::Object(m2));
        }
    }
    out.insert("method_matrix".to_string(), Value::Array(matrix));

    // open_gaps
    let gap_rows = gap_map
        .get("open_gaps")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut gaps: Vec<Value> = Vec::new();
    let mut dropped_gaps: usize = 0;
    for g in gap_rows.iter().take(max_gaps) {
        if !g.is_object() {
            continue;
        }
        let mut g2 = normalize_gap(g);
        let mut gap_tiers: HashMap<String, &'static str> = HashMap::new();
        let kept = tier_survey_ids(
            g.get("evidence"),
            &lib_ids,
            &mut stripped,
            &mut gap_tiers,
            &ground_results,
            &mut ground_cache,
            &mut state,
        );
        if kept.is_empty() {
            dropped_gaps += 1;
            continue;
        }
        let lib_n = gap_tiers.values().filter(|&&t| t == "library").count();
        let gnd_n = gap_tiers.values().filter(|&&t| t == "grounded").count();
        let mut evidence_tiers = Map::new();
        let mut unique_ev: Vec<String> = kept.clone();
        unique_ev.sort();
        unique_ev.dedup();
        for ev_id in unique_ev {
            if let Some(&tier) = gap_tiers.get(&ev_id) {
                evidence_tiers.insert(ev_id, Value::String(tier.to_string()));
            }
        }
        if let Some(g2_obj) = g2.as_object_mut() {
            g2_obj.insert("evidence".to_string(), json!(kept));
            g2_obj.insert("evidence_tiers".to_string(), Value::Object(evidence_tiers));
            g2_obj.insert("library_evidence_count".to_string(), json!(lib_n));
            g2_obj.insert("grounded_evidence_count".to_string(), json!(gnd_n));
            g2_obj.insert(
                "reference_verification".to_string(),
                json!({
                    "support": "identity_only",
                    "closest_work": "unverified",
                    "counterevidence": "unverified",
                    "note": "Preserved model claims; source existence does not establish entailment.",
                }),
            );
            g2_obj.insert("low_confidence".to_string(), Value::Bool(true));
        }
        for (k, v) in gap_tiers {
            all_tiers.insert(k, v);
        }
        gaps.push(g2);
    }
    out.insert("open_gaps".to_string(), Value::Array(gaps));

    let mut out_val = ensure_open_gap_ids(&Value::Object(out));

    let mut missing: Vec<String> = all_tiers
        .iter()
        .filter_map(|(nid, &t)| {
            if t == "grounded" {
                Some(nid.clone())
            } else {
                None
            }
        })
        .collect();
    missing.sort();
    missing.dedup();

    stripped.sort();
    stripped.dedup();

    if let Some(obj) = out_val.as_object_mut() {
        obj.insert("stripped_ids".to_string(), json!(stripped));
        obj.insert("missing_ids".to_string(), json!(missing));
        obj.insert(
            "verification_budget".to_string(),
            json!({
                "max_clusters": max_clusters,
                "max_method_matrix_rows": max_matrix_rows,
                "max_open_gaps": max_gaps,
                "max_ids_per_entry": max_ids_per_entry,
                "max_ground_probes": max_ground_probes,
                "clusters_truncated": cluster_rows.len().saturating_sub(max_clusters),
                "method_matrix_rows_truncated": matrix_rows.len().saturating_sub(max_matrix_rows),
                "open_gaps_truncated": gap_rows.len().saturating_sub(max_gaps),
                "references_truncated": state.references_truncated,
                "ground_probes": state.probes,
                "ground_batches": ground_batches,
                "ground_probes_suppressed": state.probes_suppressed,
            }),
        );
    }

    Ok(json!({
        "gap_map": out_val,
        "dropped_gaps": dropped_gaps,
    }))
}

/// Op: `finalize_survey_gap_map`
pub fn finalize_survey_gap_map(payload: &Value) -> PaperResult<Value> {
    let mut gap_map = payload
        .get("gap_map")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let direction = payload
        .get("direction")
        .and_then(Value::as_str)
        .unwrap_or("");
    let lang = payload.get("lang").and_then(Value::as_str).unwrap_or("en");
    let folder_id = payload
        .get("folder_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let inputs = payload
        .get("inputs")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let corpus_inputs = payload
        .get("corpus_inputs")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(inputs);
    let batch_failures = payload
        .get("batch_failures")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let cache_hits = payload
        .get("cache_hits")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let after_assess = payload
        .get("after_assess")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut surveyed_set: HashSet<String> = HashSet::new();
    for p in inputs {
        if let Some(obj) = p.as_object() {
            let nid = normalize_arxiv_id(obj.get("arxiv_id").unwrap_or(&Value::Null));
            if !nid.is_empty() {
                surveyed_set.insert(nid);
            }
        }
    }
    let mut surveyed_sorted: Vec<String> = surveyed_set.iter().cloned().collect();
    surveyed_sorted.sort();

    let mut corpus_set: HashSet<String> = HashSet::new();
    for p in corpus_inputs {
        if let Some(obj) = p.as_object() {
            let nid = normalize_arxiv_id(obj.get("arxiv_id").unwrap_or(&Value::Null));
            if !nid.is_empty() {
                corpus_set.insert(nid);
            }
        }
    }
    let mut unread_sorted: Vec<String> = corpus_set.difference(&surveyed_set).cloned().collect();
    unread_sorted.sort();

    if !after_assess {
        gap_map
            .entry("schema_version".to_string())
            .or_insert_with(|| json!(OPEN_GAPS_SCHEMA_VERSION));
        gap_map.insert(
            "direction".to_string(),
            Value::String(direction.to_string()),
        );
        gap_map.insert("lang".to_string(), Value::String(lang.to_string()));
        gap_map.insert(
            "library_folder_id".to_string(),
            Value::String(folder_id.to_string()),
        );
        gap_map.insert("surveyed_count".to_string(), json!(inputs.len()));
        gap_map.insert("surveyed_arxiv_ids".to_string(), json!(surveyed_sorted));
        gap_map.insert(
            "coverage".to_string(),
            json!({
                "mode": "hierarchical_all_admitted_excerpts",
                "corpus_count": corpus_inputs.len(),
                "complete": inputs.len() == corpus_inputs.len(),
                "batch_failures": batch_failures,
                "cache_hits": cache_hits,
                "selected_count": inputs.len(),
                "selected_arxiv_ids": surveyed_sorted,
                "unread_arxiv_ids": unread_sorted,
                "full_papers_read": 0,
                "source_prefix_chars": PAPER_FANIN_MAX_TEXT_CHARS,
                "max_corpus_papers": PAPER_SURVEY_MAX_PAPERS,
                "max_working_set_papers": PAPER_SURVEY_WORKING_SET_PAPERS,
                "max_context_chars": PAPER_SURVEY_CONTEXT_CHARS,
            }),
        );
        if let Some(cards) = payload.get("evidence_cards") {
            gap_map.insert("evidence_cards".to_string(), cards.clone());
        }
    }

    if after_assess
        || payload
            .get("compute_matrix_coverage")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    {
        if !batch_failures.is_empty() {
            if let Some(gaps) = gap_map.get_mut("open_gaps").and_then(Value::as_array_mut) {
                for gap in gaps {
                    if let Some(gobj) = gap.as_object_mut() {
                        gobj.insert("assessment_incomplete".to_string(), Value::Bool(true));
                        gobj.insert("low_confidence".to_string(), Value::Bool(true));
                        if gobj.get("status").and_then(Value::as_str) != Some("closed") {
                            gobj.insert(
                                "status".to_string(),
                                Value::String("uncertain".to_string()),
                            );
                        }
                    }
                }
            }
        }

        let mut matrix_ids: HashSet<String> = HashSet::new();
        if let Some(matrix) = gap_map.get("method_matrix").and_then(Value::as_array) {
            for row in matrix {
                if let Some(robj) = row.as_object() {
                    let nid = normalize_arxiv_id(robj.get("paper").unwrap_or(&Value::Null));
                    if !nid.is_empty() {
                        matrix_ids.insert(nid);
                    }
                }
            }
        }
        let covered_count = surveyed_set.intersection(&matrix_ids).count();
        let total = surveyed_set.len();
        let ratio = if total > 0 {
            py_round_digits(covered_count as f64 / total as f64, 3)
        } else {
            0.0
        };
        let mut missing_arxiv_ids: Vec<String> =
            surveyed_set.difference(&matrix_ids).cloned().collect();
        missing_arxiv_ids.sort();
        gap_map.insert(
            "method_matrix_coverage".to_string(),
            json!({
                "covered": covered_count,
                "total": total,
                "ratio": ratio,
                "missing_arxiv_ids": missing_arxiv_ids,
            }),
        );
    }

    Ok(Value::Object(gap_map))
}

// ── Deep Pass 2: Video Abstract Dedup Key ─────────────────────────────────

/// Op: `build_video_abstract_dedup_key`
pub fn build_video_abstract_dedup_key(payload: &Value) -> PaperResult<Value> {
    let paper_hash = payload
        .get("paper_hash")
        .and_then(Value::as_str)
        .unwrap_or("");
    let lang = payload.get("lang").and_then(Value::as_str).unwrap_or("zh");
    let voice = payload.get("voice").and_then(Value::as_str).unwrap_or("");
    let narration = payload
        .get("narration")
        .map(|v| is_truthy_json(Some(v)))
        .unwrap_or(true);
    let burn_in = payload
        .get("burn_in")
        .map(|v| is_truthy_json(Some(v)))
        .unwrap_or(false);
    let quality = payload
        .get("quality")
        .and_then(Value::as_str)
        .unwrap_or("standard");
    let scene_author = match payload.get("scene_author") {
        None | Some(Value::Null) => Value::Null,
        Some(v) => Value::Bool(is_truthy_json(Some(v))),
    };
    let model = payload.get("model").and_then(Value::as_str).unwrap_or("");

    let dedup_key = json!([
        "paper",
        paper_hash,
        lang,
        voice,
        narration,
        burn_in,
        quality,
        scene_author,
        model,
    ]);

    let user_dedup_key = if let Some(uid) = payload.get("user_id").and_then(Value::as_i64) {
        json!([
            uid,
            "paper",
            paper_hash,
            lang,
            voice,
            narration,
            burn_in,
            quality,
            scene_author,
            model,
        ])
    } else {
        Value::Null
    };

    Ok(json!({
        "dedup_key": dedup_key,
        "user_dedup_key": user_dedup_key,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn method_excerpt_prefers_method_heading() {
        let text = "Abstract text about things.\n\n1 Introduction\nHello world intro.\n\n3 Method\nWe propose a cache.\nMore method details follow here.";
        let excerpt = method_excerpt(text, 80);
        assert!(excerpt.contains("Method"), "excerpt={excerpt}");
        assert!(excerpt.contains("We propose a cache"), "excerpt={excerpt}");
    }

    #[test]
    fn judge_prompt_includes_method_excerpt_when_present() {
        let idea = json!({"title":"T","core_mechanism":"new mech"});
        let prior = json!({"retrieved":[{"arxiv_id":"2401.00001","title":"Neigh","summary":"abs","method_excerpt":"METHODBODY"}]});
        let prompt = judge_evidence_prompt(&idea, &prior, None);
        assert!(
            prompt.contains("method excerpt: METHODBODY"),
            "prompt={prompt}"
        );
        let prior2 =
            json!({"retrieved":[{"arxiv_id":"2401.00001","title":"Neigh","summary":"abs"}]});
        let prompt2 = judge_evidence_prompt(&idea, &prior2, None);
        assert!(!prompt2.contains("method excerpt"), "prompt={prompt2}");
    }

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
    fn video_slice_and_timeline_enforce_duration_clamping_text_fidelity_and_continuity() {
        let src = "First sentence explains caching. \
            Second sentence introduces adaptive eviction! \
            Third sentence reports a 2.4x gain?";
        let beats = slice_abstract_beats(src, 3, "en");
        assert_eq!(beats.len(), 3);
        assert_eq!(beats[0]["text"], "First sentence explains caching.");
        assert_eq!(
            beats[1]["text"],
            "Second sentence introduces adaptive eviction!"
        );
        assert_eq!(beats[2]["text"], "Third sentence reports a 2.4x gain?");
        assert!(beats
            .iter()
            .all(|b| b["text"].as_str().unwrap().chars().count() <= BEAT_CHAR_BUDGET));

        // Long sentences exceeding BEAT_CHAR_BUDGET are bounded cleanly without panicking.
        let long_beats = slice_abstract_beats(
            "A very long opening sentence with many extra technical words that deliberately exceeds the beat character budget.",
            1,
            "en",
        );
        assert_eq!(long_beats.len(), 1);
        assert!(long_beats[0]["text"].as_str().unwrap().chars().count() <= BEAT_CHAR_BUDGET);

        // Short beat clamps up to MIN_SCENE_S; longer beat scales linearly at chars / CHARS_PER_SECOND.
        let custom_beats = vec![
            json!({"text": "Short.", "on_screen": "Slide 1", "visual": "diagram", "assets": ["fig1.png"]}),
            json!({"text": "A".repeat(45), "on_screen": "Slide 2", "visual": "chart", "assets": []}),
            json!({"text": "B".repeat(30), "on_screen": "Slide 3", "visual": "table", "assets": []}),
        ];
        let scenes = video_timeline(&custom_beats, 5.0, 4.0, 12.0).unwrap();
        assert_eq!(scenes.len(), 3);
        assert_eq!(scenes[0]["id"], "scene-001");
        assert_eq!(scenes[0]["start"], 0.0);
        assert_eq!(scenes[0]["end"], 4.0); // 6 / 5.0 = 1.2 -> clamped to min_scene_s = 4.0
        assert_eq!(scenes[0]["text"], "Short.");
        assert_eq!(scenes[0]["on_screen"], "Slide 1");
        assert_eq!(scenes[0]["assets"], json!(["fig1.png"]));

        assert_eq!(scenes[1]["id"], "scene-002");
        assert_eq!(scenes[1]["start"], 4.0);
        assert_eq!(scenes[1]["end"], 13.0); // 45 / 5.0 = 9.0s -> 4.0 + 9.0 = 13.0
        assert_eq!(scenes[1]["text"], "A".repeat(45));

        assert_eq!(scenes[2]["id"], "scene-003");
        assert_eq!(scenes[2]["start"], 13.0);
        assert_eq!(scenes[2]["end"], 19.0); // 30 / 5.0 = 6.0s -> 13.0 + 6.0 = 19.0
        for pair in scenes.windows(2) {
            assert_eq!(pair[0]["end"], pair[1]["start"]);
        }

        // Beat reaching or exceeding max_scene_s ceiling fails closed with ValueError.
        let over_ceiling =
            video_timeline(&[json!({"text": "X".repeat(60)})], 5.0, 4.0, 12.0).unwrap_err();
        assert_eq!(over_ceiling.error_type, "ValueError");
        assert!(
            over_ceiling
                .message
                .contains("beat 1 needs 12.0s (> 12s ceiling)"),
            "{}",
            over_ceiling.message
        );

        // Non-object beat entry fails closed with ValueError.
        let bad_beat = video_timeline(&[json!("not-an-object")], 5.0, 4.0, 12.0).unwrap_err();
        assert_eq!(bad_beat.error_type, "ValueError");
        assert_eq!(bad_beat.message, "beat must be an object");

        // Blank/whitespace input produces zero beats.
        assert!(slice_abstract_beats("   \n\n  ", 3, "en").is_empty());
    }

    #[test]
    fn verify_gap_map_three_tier_classification() {
        let gap_map = json!({
            "clusters": [{"name": "C1", "papers": ["2501.00001v2", "2501.00002", "9999.99999"]}],
            "method_matrix": [
                {"paper": "2501.00001", "method": "A"},
                {"paper": "9999.99999", "method": "Hallucinated"},
            ],
            "open_gaps": [
                {"id": "gap_1", "gap": "Valid", "evidence": ["2501.00001", "2501.00002"]},
                {"id": "gap_2", "gap": "Halluc", "evidence": ["9999.99999"]},
            ],
        });
        let res = verify_gap_map_against_library(&json!({
            "gap_map": gap_map,
            "lib_ids": ["2501.00001"],
            "ground_results": {"2501.00002": true, "9999.99999": false},
        }))
        .unwrap();
        let gm = &res["gap_map"];
        assert_eq!(res["dropped_gaps"], 1);
        assert_eq!(gm["open_gaps"].as_array().unwrap().len(), 1);
        assert_eq!(gm["missing_ids"], json!(["2501.00002"]));
        assert_eq!(gm["stripped_ids"], json!(["9999.99999"]));
        assert_eq!(gm["open_gaps"][0]["library_evidence_count"], 1);
        assert_eq!(gm["open_gaps"][0]["grounded_evidence_count"], 1);
        assert_eq!(gm["method_matrix"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn ideation_and_prosecution_share_the_survey_boundary_and_decisive_test() {
        let gap = json!({"id":"gap","scoped_claim":"only on repeated inputs",
            "closest_work":"pooling","unknowns":"generalization","falsifier":"equal loss",
            "counterevidence":"strong control","consequence":"lost retrievals"});
        let built = build_ideate_generation_messages(&json!({"direction":"cache",
            "open_gaps":{"open_gaps":[gap]}}))
        .unwrap();
        let judge = judge_evidence_prompt(&json!({}), &json!({}), Some(&gap));
        for field in [
            "scoped_claim",
            "closest_work",
            "unknowns",
            "falsifier",
            "counterevidence",
            "consequence",
        ] {
            let value = gap[field].as_str().unwrap();
            assert!(built["messages"][1]["content"]
                .as_str()
                .unwrap()
                .contains(value));
            assert!(judge.contains(value));
        }
    }

    #[test]
    fn ideate_ladder_and_verdict_settlement() {
        let ladder = plan_novelty_retrieval_ladder(&json!({
            "idea": {"title": "Predictive Delta KV Cache", "prior_art": ["2501.00001v2"]},
            "batch_terms": [
                "sparse routing kv cache",
                "quantized attention kv cache",
                "sliding window kv cache"
            ],
            "excluded_ids": ["2501.00009"],
        }))
        .unwrap();
        assert_eq!(ladder["attempts"][0]["mode"], "fielded_t1");
        assert_eq!(ladder["self_reported_ids"], json!(["2501.00001"]));

        let settled = settle_ideate_verdicts(&json!({
            "direction": "KV cache",
            "lang": "en",
            "threshold": 4.0,
            "raw_count": 1,
            "truncated_ideas": 0,
            "overflow_audit": [],
            "rejected_indexed": [],
            "prepared_verdicts": [{
                "raw_index": 0,
                "idea": {"title": "Idea 1", "linked_gap_id": "gap_1"},
                "prior_set": {
                    "retrieved_ids": ["2501.00001"],
                    "self_reported_ids": [],
                    "novelty_basis": "retrieved",
                    "retrieval_query": "kv cache",
                    "query_source": "fallback",
                    "query_mode": "fielded_t1",
                },
                "gap": {"id": "gap_1", "low_confidence": true},
                "prior_art_dropped": 0,
                "verdict": {
                    "scores": {"novelty": 5, "falsifiability": 5, "mechanism_depth": 5, "value": 5},
                    "overall": 5.0,
                    "closest_neighbor": "2501.00001v1",
                },
            }],
            "usage": {},
        }))
        .unwrap();
        assert_eq!(settled["gate_reached"], "accepted");
        assert_eq!(settled["accepted"][0]["scores"]["value"], 4);
        assert_eq!(settled["accepted"][0]["overall"], 4.75);
    }
}
