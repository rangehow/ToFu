//! Number and citation provenance gate (ports `lib/longform/documents/provenance.py`).

use crate::decimal_util::ExactDecimal;
use crate::json_util::py_repr_str;
use crate::longform::latex_scan::{blank_latex_comments, group_end_bytes};
use fancy_regex::Regex as FancyRegex;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

const NUMBER_PAT: &str =
    r"\d{1,3}(?:(?:,|\{,\})\d{3})+(?:\.\d+)?|\d+(?:\.\d+)?|(?<![^\s(\[$=<>~{,;:])\.\d+";

fn re_value() -> &'static FancyRegex {
    static RE: OnceLock<FancyRegex> = OnceLock::new();
    RE.get_or_init(|| {
        let pat = format!(r"(?<![A-Za-z_\d])(?<!\d\.)(?<![A-Za-z]-)({NUMBER_PAT})");
        FancyRegex::new(&pat).unwrap()
    })
}

fn re_source() -> &'static FancyRegex {
    static RE: OnceLock<FancyRegex> = OnceLock::new();
    RE.get_or_init(|| {
        let pat = format!(r"(?<!\d)(?<!\d\.)({NUMBER_PAT})");
        FancyRegex::new(&pat).unwrap()
    })
}

fn re_cite_keys() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\\(?:no)?cite[A-Za-z]*\*?(?:\s*\[[^\]]*\])*\s*\{([^}]*)\}").unwrap()
    })
}

fn re_bibitem() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\bibitem\s*(?:\[[^\]]*\])?\s*\{([^}]*)\}").unwrap())
}

fn re_percent_at_start() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\s*(?:\\?%|percent\b)").unwrap())
}

fn re_command() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\([A-Za-z@]+)\*?").unwrap())
}

fn re_linebreak_option() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\\\\*?\s*\[[^\]]*\]").unwrap())
}

fn re_dimension() -> &'static FancyRegex {
    static RE: OnceLock<FancyRegex> = OnceLock::new();
    RE.get_or_init(|| {
        FancyRegex::new(
            r"-?(?:\d+(?:\.\d*)?|\.\d+)(?:(?:pt|mm|cm|em|ex|bp|sp|pc|dd|mu|in)(?![A-Za-z])|\s*\\(?:line|text|column|paper)(?:width|height)|\s*\\(?:hsize|vsize|baselineskip|tabcolsep|arraycolsep|fill)\b)",
        )
        .unwrap()
    })
}

fn re_arraystretch() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"\\(?:renewcommand\s*\{?\s*\\arraystretch\s*\}?|def\s*\\arraystretch)\s*\{[^{}]*\}",
        )
        .unwrap()
    })
}

fn re_sent_before() -> &'static FancyRegex {
    static RE: OnceLock<FancyRegex> = OnceLock::new();
    RE.get_or_init(|| FancyRegex::new(r"[.!?]\s+(?=[A-Z\\])").unwrap())
}

fn re_sent_after() -> &'static FancyRegex {
    static RE: OnceLock<FancyRegex> = OnceLock::new();
    RE.get_or_init(|| FancyRegex::new(r"[.!?](?=\s|$)").unwrap())
}

fn is_identifier_command(name: &str) -> bool {
    matches!(
        name,
        "nocite"
            | "ref"
            | "eqref"
            | "autoref"
            | "cref"
            | "Cref"
            | "vref"
            | "pageref"
            | "nameref"
            | "cpageref"
            | "Cpageref"
            | "labelcref"
            | "label"
            | "includegraphics"
            | "url"
            | "input"
            | "include"
            | "usepackage"
            | "RequirePackage"
            | "documentclass"
            | "bibliography"
            | "bibliographystyle"
            | "bibitem"
            | "setlength"
            | "addtolength"
            | "setcounter"
            | "addtocounter"
            | "vspace"
            | "hspace"
            | "vskip"
            | "hskip"
            | "cline"
            | "cmidrule"
            | "definecolor"
            | "color"
            | "begin"
            | "end"
            | "newcolumntype"
            | "fontsize"
            | "linespread"
            | "hypersetup"
            | "captionsetup"
            | "rule"
            | "graphicspath"
            | "pdfoutput"
    )
}

fn leading_argument_count(name: &str) -> Option<usize> {
    Some(match name {
        "multicolumn" | "multirow" | "resizebox" => 2,
        "scalebox" | "raisebox" | "rotatebox" | "textcolor" | "colorbox" | "cellcolor"
        | "rowcolor" | "href" | "parbox" | "adjustbox" => 1,
        "makebox" | "framebox" => 0,
        _ => return None,
    })
}

fn skip_space_bytes(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b'\t') {
        i += 1;
    }
    i
}

/// Exact port of `content_view(text, comments=True)`. Preserves byte/char alignment for lines.
pub fn content_view(text: &str, comments: bool) -> String {
    let owned;
    let work: &str = if comments {
        owned = blank_latex_comments(text);
        &owned
    } else {
        text
    };
    let mut spans: Vec<(usize, usize)> = Vec::new();
    for m in re_linebreak_option().find_iter(work) {
        spans.push((m.start(), m.end()));
    }
    for m in re_arraystretch().find_iter(work) {
        spans.push((m.start(), m.end()));
    }
    let mut pos = 0usize;
    while pos <= work.len() {
        match re_dimension().find_from_pos(work, pos) {
            Ok(Some(m)) => {
                spans.push((m.start(), m.end()));
                pos = m.end().max(pos + 1);
            }
            _ => break,
        }
    }
    let bytes = work.as_bytes();
    for caps in re_command().captures_iter(work) {
        let full = caps.get(0).unwrap();
        let name = &caps[1];
        let (kind_all, keep_after) = if name.starts_with("cite") || is_identifier_command(name) {
            (true, None)
        } else if let Some(k) = leading_argument_count(name) {
            (false, Some(k))
        } else {
            (false, Some(0))
        };
        let mut i = full.end();
        let mut braces = 0usize;
        loop {
            i = skip_space_bytes(bytes, i);
            if i < bytes.len() && bytes[i] == b'[' {
                let Some(end) = group_end_bytes(work, i, b'[', b']') else {
                    break;
                };
                spans.push((i, end));
                i = end;
            } else if i < bytes.len()
                && bytes[i] == b'{'
                && (kind_all || keep_after.is_some_and(|k| braces < k))
            {
                let Some(end) = group_end_bytes(work, i, b'{', b'}') else {
                    break;
                };
                spans.push((i, end));
                i = end;
                braces += 1;
            } else {
                break;
            }
        }
    }
    // Mark blanked byte ranges; replace every non-'\n' char inside any span with ' '
    let mut mask = vec![false; work.len()];
    for (s, e) in spans {
        for b in &mut mask[s.min(work.len())..e.min(work.len())] {
            *b = true;
        }
    }
    let mut out = String::with_capacity(work.len());
    for (idx, ch) in work.char_indices() {
        if mask[idx] && ch != '\n' {
            out.push(' ');
        } else {
            out.push(ch);
        }
    }
    out
}

fn places(token: &str) -> i64 {
    match token.split_once('.') {
        Some((_, frac)) => frac.len() as i64,
        None => 0,
    }
}

/// `(key, char_offset)` matching Python `cite_keys`.
pub fn cite_keys(text: &str) -> Vec<(String, usize)> {
    let cleaned = blank_latex_comments(text);
    let mut out = Vec::new();
    for caps in re_cite_keys().captures_iter(&cleaned) {
        let start_byte = caps.get(0).unwrap().start();
        let start_char = cleaned[..start_byte].chars().count();
        for key in caps[1].split(',') {
            let k = key.trim();
            if !k.is_empty() {
                out.push((k.to_string(), start_char));
            }
        }
    }
    out
}

fn citation_keys_byte_offsets(text: &str) -> Vec<(String, usize)> {
    let mut found = Vec::new();
    for pat in [re_cite_keys(), re_bibitem()] {
        for caps in pat.captures_iter(text) {
            let start = caps.get(0).unwrap().start();
            for key in caps[1].split(',') {
                let k = key.trim();
                if !k.is_empty() {
                    found.push((k.to_string(), start));
                }
            }
        }
    }
    found
}

#[derive(Debug, Clone)]
pub struct SourcePool {
    origin: HashMap<ExactDecimal, (String, String)>,
    sorted: Vec<ExactDecimal>,
    percents: Vec<ExactDecimal>,
    pub citations: HashSet<String>,
}

impl SourcePool {
    pub fn new(sources: &Map<String, Value>, bib_keys: &[String]) -> Self {
        let mut origin: HashMap<ExactDecimal, (String, String)> = HashMap::new();
        let mut percents_set: HashSet<ExactDecimal> = HashSet::new();
        let mut citations: HashSet<String> = bib_keys.iter().cloned().collect();

        for (name, val) in sources {
            let text = val.as_str().unwrap_or("");
            let mut pos = 0usize;
            while pos <= text.len() {
                match re_source().captures_from_pos(text, pos) {
                    Ok(Some(caps)) => {
                        let m0 = caps.get(0).unwrap();
                        let m1 = caps.get(1).unwrap();
                        if let Some(dec) = ExactDecimal::parse_token(m1.as_str()) {
                            origin
                                .entry(dec.clone())
                                .or_insert_with(|| (m1.as_str().to_string(), name.clone()));
                            if re_percent_at_start().is_match(&text[m0.end()..]) {
                                percents_set.insert(dec);
                            }
                        }
                        pos = m0.end().max(pos + 1);
                    }
                    _ => break,
                }
            }
            for (key, _) in citation_keys_byte_offsets(text) {
                citations.insert(key);
            }
        }
        let mut sorted: Vec<ExactDecimal> = origin.keys().cloned().collect();
        sorted.sort();
        let mut percents: Vec<ExactDecimal> = percents_set.into_iter().collect();
        percents.sort();

        Self {
            origin,
            sorted,
            percents,
            citations,
        }
    }

    pub fn trace(&self, token: &str, percent: bool) -> Option<Value> {
        let value = ExactDecimal::parse_token(token)?;
        if let Some((sv, src)) = self.origin.get(&value) {
            return Some(json!({
                "how": "exact",
                "source_value": sv,
                "source": src,
            }));
        }
        let half = ExactDecimal::half_ulp(places(token));
        // (how, scale_shift, pool): scale = 10^scale_shift; dividing by scale = scale10(-scale_shift)
        let mut searches: Vec<(&str, i64, &[ExactDecimal])> = vec![
            ("rounded", 0, &self.sorted),
            ("rescaled fraction", -2, &self.percents),
        ];
        if percent {
            searches.insert(1, ("rescaled percent", 2, &self.sorted));
        }
        for (how, scale_shift, pool) in searches {
            let low = value.sub(&half).scale10(-scale_shift);
            let high = value.add(&half).scale10(-scale_shift);
            let lo_idx = pool.partition_point(|x| x < &low);
            let hi_idx = pool.partition_point(|x| x <= &high);
            let candidates = &pool[lo_idx..hi_idx];
            if !candidates.is_empty() {
                let best = candidates
                    .iter()
                    .min_by(|a, b| {
                        let da = a.scale10(scale_shift).sub(&value).abs();
                        let db = b.scale10(scale_shift).sub(&value).abs();
                        da.cmp(&db)
                    })
                    .unwrap();
                let (sv, src) = &self.origin[best];
                return Some(json!({
                    "how": how,
                    "source_value": sv,
                    "source": src,
                }));
            }
        }
        None
    }
}

fn location_at_char(text: &str, char_offset: usize) -> (usize, String) {
    let byte_offset = text
        .char_indices()
        .nth(char_offset)
        .map(|(i, _)| i)
        .unwrap_or(text.len());
    location_at_byte(text, byte_offset)
}

fn location_at_byte(text: &str, offset: usize) -> (usize, String) {
    let safe_off = offset.min(text.len());
    let line = text[..safe_off].bytes().filter(|&b| b == b'\n').count() + 1;
    let start = text[..safe_off].rfind('\n').map(|p| p + 1).unwrap_or(0);
    let end = text[safe_off..]
        .find('\n')
        .map(|p| safe_off + p)
        .unwrap_or(text.len());
    let before_slice = &text[start..safe_off];
    let mut last_before = 0usize;
    let mut pos = 0usize;
    while pos <= before_slice.len() {
        match re_sent_before().find_from_pos(before_slice, pos) {
            Ok(Some(m)) => {
                last_before = m.end();
                pos = m.end().max(pos + 1);
            }
            _ => break,
        }
    }
    let after_slice = &text[safe_off..end];
    let ctx_end = match re_sent_after().find(after_slice) {
        Ok(Some(m)) => safe_off + m.end(),
        _ => end,
    };
    let ctx = text[start + last_before..ctx_end].trim().to_string();
    (line, ctx)
}

pub fn check_with_pool(outputs: &Map<String, Value>, pool: &SourcePool, latex: bool) -> Value {
    let mut unsourced: Vec<Value> = Vec::new();
    let mut rounded: Vec<Value> = Vec::new();
    let mut numbers = 0usize;
    let mut citations = 0usize;

    for (name, val) in outputs {
        let text = val.as_str().unwrap_or("");
        let view = content_view(text, latex);
        let mut pos = 0usize;
        while pos <= view.len() {
            match re_value().captures_from_pos(&view, pos) {
                Ok(Some(caps)) => {
                    let m0 = caps.get(0).unwrap();
                    let m1 = caps.get(1).unwrap();
                    numbers += 1;
                    let token = m1.as_str();
                    // Note: content_view replaces non-'\n' chars 1-to-1 with ASCII spaces,
                    // which can change byte lengths when multibyte UTF-8 chars were blanked,
                    // while preserving exact char indices!
                    let char_start = view[..m1.start()].chars().count();
                    let (line, context) = location_at_char(text, char_start);
                    let row = json!({
                        "kind": "number",
                        "value": token,
                        "location": format!("{name}:{line}"),
                        "context": context,
                    });
                    let is_pct = re_percent_at_start().is_match(&view[m1.end()..]);
                    match pool.trace(token, is_pct) {
                        None => unsourced.push(row),
                        Some(tr) => {
                            if tr.get("how").and_then(Value::as_str) != Some("exact") {
                                let mut merged = row.as_object().cloned().unwrap();
                                if let Some(to) = tr.as_object() {
                                    for (k, v) in to {
                                        merged.insert(k.clone(), v.clone());
                                    }
                                }
                                rounded.push(Value::Object(merged));
                            }
                        }
                    }
                    pos = m0.end().max(pos + 1);
                }
                _ => break,
            }
        }
        for (key, byte_off) in citation_keys_byte_offsets(text) {
            citations += 1;
            if !pool.citations.contains(&key) {
                let (line, context) = location_at_byte(text, byte_off);
                unsourced.push(json!({
                    "kind": "citation",
                    "value": key,
                    "location": format!("{name}:{line}"),
                    "context": context,
                }));
            }
        }
    }
    json!({
        "unsourced": unsourced,
        "rounded": rounded,
        "checked": {
            "numbers": numbers,
            "citations": citations,
        }
    })
}

pub fn check_texts(
    outputs: &Map<String, Value>,
    sources: &Map<String, Value>,
    bib_keys: &[String],
    latex: bool,
) -> Value {
    let pool = SourcePool::new(sources, bib_keys);
    check_with_pool(outputs, &pool, latex)
}

pub fn describe(row: &Value) -> String {
    let kind = row.get("kind").and_then(Value::as_str).unwrap_or("");
    let value = row.get("value").and_then(Value::as_str).unwrap_or("");
    let location = row.get("location").and_then(Value::as_str).unwrap_or("");
    let context = row.get("context").and_then(Value::as_str).unwrap_or("");
    format!(
        "deliver.provenance: unsourced {} {} at {}: {}",
        kind,
        py_repr_str(value),
        location,
        context
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_provenance_rounding_and_rescaling() {
        let mut sources = Map::new();
        sources.insert("log.txt".into(), json!("acc=0.6148 latency=12.34ms"));
        let mut outputs = Map::new();
        outputs.insert(
            "sec.tex".into(),
            json!(r"We reach 61.5\% and 99.9\% accuracy."),
        );
        let res = check_texts(&outputs, &sources, &[], true);
        assert_eq!(res["rounded"].as_array().unwrap().len(), 1);
        assert_eq!(res["rounded"][0]["how"], "rescaled percent");
        assert_eq!(res["unsourced"].as_array().unwrap().len(), 1);
        assert_eq!(res["unsourced"][0]["value"], "99.9");
    }
}
