//! Pure-Rust BibTeX, DOI/OpenAlex/arXiv identifier normalization, citation
//! verification/classification, citation audit, and PDF-URL helpers.
//!
//! Replaces pure-domain logic in:
//!   - `lib/paper/bib.py`
//!   - `lib/paper/citations.py`
//!   - `lib/paper/builds/citation_audit.py`
//!   - `lib/paper/arxiv.py`
//!   - `lib/paper/pdf_url.py`

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::OnceLock;

use percent_encoding::percent_decode_str;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization;
use url::Url;

use crate::error::{PaperError, PaperResult};

pub const MAX_BIB_ENTRIES: usize = 4096;
pub const MAX_BIB_BYTES: usize = 4 * 1024 * 1024;
const MAX_AUTHORS: usize = 8;
const SIMILARITY_THRESHOLD: f64 = 0.85;
const YEAR_TOLERANCE: i64 = 1;
const MIN_ANCHOR_CHARS: usize = 4;
const MAX_ANCHOR_CHARS: usize = 300;
const PDF_URL_MAX_LEN: usize = 2000;
const AUDIT_MAX_ROWS: usize = 24;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BibEntry {
    pub key: String,
    pub entry_type: String,
    pub line: usize,
}

fn re_entry_head() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"@([A-Za-z]+)\s*[{(]\s*").unwrap())
}

fn re_entry_head_no_ws() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"@([A-Za-z]+)\s*[{(]").unwrap())
}

fn re_bib_key_valid() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"^[^\s,\{\}@#%="()]+$"#).unwrap())
}

fn re_key() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z0-9:_./-]{1,64}$").unwrap())
}

fn re_arxiv_citation() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^(?:arxiv:)?(\d{4}\.\d{4,5})(v\d+)?$").unwrap())
}

fn re_openalex_id() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^(?:https?://openalex\.org/)?(W\d{1,12})$").unwrap())
}

fn re_doi_prefix() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^10\.\d{4,9}/").unwrap())
}

fn re_bib_head() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"@\s*([A-Za-z]+)\s*[{(]\s*([^,\s\}]{1,256})").unwrap())
}

fn re_field_head() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"(?i)\b(doi|title|author|year)\s*=\s*([{"']?)"#).unwrap())
}

fn re_cite() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"\\(?:cite|citep|citet|citealt|citealp|citeauthor|citeyear|citeyearpar|parencite|textcite|autocite|footcite|smartcite|supercite|nocite)\s*(?:\[[^\]]{0,200}\])*\s*\{([^}]{1,2000})\}",
        )
        .unwrap()
    })
}

fn re_ref() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"\\(?:ref|eqref|autoref|cref|Cref|vref|vpageref|pageref|nameref)\s*(?:\[[^\]]{0,200}\])?\s*\{([^}]{1,512})\}",
        )
        .unwrap()
    })
}

fn re_label() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\label\s*\{([^}]{1,512})\}").unwrap())
}

fn re_bibliography() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\bibliography\s*\{([^}]{1,512})\}").unwrap())
}

fn re_addbibresource() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\\addbibresource(?:\[[^\]]{0,200}\])?\s*\{([^}]{1,512})\}").unwrap()
    })
}

fn re_and_split() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\s+and\s+").unwrap())
}

fn re_alnum_ascii() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[A-Za-z0-9]+").unwrap())
}

fn re_non_alnum_lower() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[^a-z0-9]+").unwrap())
}

fn re_ws() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\s+").unwrap())
}

fn re_macro_param() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^#+[1-9]$").unwrap())
}

fn re_log_citation() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"Citation `([^']+)'").unwrap())
}

fn re_log_reference() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"Reference `([^']+)'").unwrap())
}

fn re_fielded_syntax() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?:\b(?:ti|abs|au|cat|jr|rn|id|all)\s*:)|(?:\s(?:AND|OR|ANDNOT)\s)").unwrap()
    })
}

/// Strip unescaped `%...` TeX comments while preserving line breaks.
pub fn strip_tex_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && (i == 0 || bytes[i - 1] != b'\\') {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else {
            let ch = text[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn slice_chars_end(s: &str, start_byte: usize, max_chars: usize) -> usize {
    for (count, (rel_idx, _)) in s[start_byte..].char_indices().enumerate() {
        if count == max_chars {
            return start_byte + rel_idx;
        }
    }
    s.len()
}

/// Minimal, bounded BibTeX entry extraction (`lib/paper/bib.py::parse_entries`).
pub fn parse_bib_entries(text: &str, max_entries: usize) -> (Vec<BibEntry>, Vec<String>) {
    let mut entries = Vec::new();
    let mut duplicates = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for cap in re_entry_head().captures_iter(text) {
        let entry_type = cap[1].to_ascii_lowercase();
        if matches!(entry_type.as_str(), "comment" | "preamble" | "string") {
            continue;
        }
        let m_full = cap.get(0).unwrap();
        let search_end = slice_chars_end(text, m_full.end(), 300);
        let Some(rel_comma) = text[m_full.end()..search_end].find(',') else {
            continue;
        };
        let comma = m_full.end() + rel_comma;
        let key = text[m_full.end()..comma].trim();
        if key.is_empty() || key.chars().count() > 256 || !re_bib_key_valid().is_match(key) {
            continue;
        }
        let line = text[..m_full.start()]
            .bytes()
            .filter(|&b| b == b'\n')
            .count()
            + 1;
        if seen.contains(key) {
            if !duplicates.iter().any(|d| d == key) {
                duplicates.push(key.to_owned());
            }
        } else {
            seen.insert(key.to_owned());
            entries.push(BibEntry {
                key: key.to_owned(),
                entry_type,
                line,
            });
            if entries.len() >= max_entries {
                break;
            }
        }
    }
    (entries, duplicates)
}

fn translate_ligatures(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            'œ' => out.push_str("oe"),
            'Œ' => out.push_str("Oe"),
            'æ' => out.push_str("ae"),
            'Æ' => out.push_str("Ae"),
            'ß' => out.push_str("ss"),
            'ø' => out.push('o'),
            'Ø' => out.push('O'),
            'đ' => out.push('d'),
            'Đ' => out.push('D'),
            'ł' => out.push('l'),
            'Ł' => out.push('L'),
            'ð' => out.push('d'),
            'þ' => out.push_str("th"),
            other => out.push(other),
        }
    }
    out
}

pub fn ascii_fold(text: &str) -> String {
    translate_ligatures(text)
        .nfkd()
        .filter(|c| c.is_ascii())
        .collect()
}

pub fn normalize_title(text: &str) -> String {
    let folded = ascii_fold(text).to_ascii_lowercase();
    let replaced = re_non_alnum_lower().replace_all(&folded, " ");
    re_ws().replace_all(replaced.trim(), " ").into_owned()
}

/// Exact Python `difflib.SequenceMatcher(None, a, b).ratio()` over char slices.
pub fn sequence_matcher_ratio(a: &str, b: &str) -> f64 {
    let ac: Vec<char> = a.chars().collect();
    let bc: Vec<char> = b.chars().collect();
    let total = ac.len() + bc.len();
    if total == 0 {
        return 1.0;
    }
    let mut b2j: HashMap<char, Vec<usize>> = HashMap::new();
    for (i, &ch) in bc.iter().enumerate() {
        b2j.entry(ch).or_default().push(i);
    }
    // Python autojunk heuristic for len >= 200.
    let mut popular: HashSet<char> = HashSet::new();
    let n = bc.len();
    if n >= 200 {
        let ntest = n / 100 + 1;
        for (&ch, idxs) in &b2j {
            if idxs.len() > ntest {
                popular.insert(ch);
            }
        }
        for ch in &popular {
            b2j.remove(ch);
        }
    }

    let find_longest_match =
        |alo: usize, ahi: usize, blo: usize, bhi: usize| -> (usize, usize, usize) {
            let mut besti = alo;
            let mut bestj = blo;
            let mut bestsize = 0usize;
            let mut j2len: HashMap<usize, usize> = HashMap::new();
            for (i, ch) in ac.iter().enumerate().take(ahi).skip(alo) {
                let mut newj2len: HashMap<usize, usize> = HashMap::new();
                if let Some(indices) = b2j.get(ch) {
                    for &j in indices {
                        if j < blo {
                            continue;
                        }
                        if j >= bhi {
                            break;
                        }
                        let k = if j > 0 {
                            j2len.get(&(j - 1)).copied().unwrap_or(0) + 1
                        } else {
                            1
                        };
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
            while besti > alo
                && bestj > blo
                && !popular.contains(&bc[bestj - 1])
                && ac[besti - 1] == bc[bestj - 1]
            {
                besti -= 1;
                bestj -= 1;
                bestsize += 1;
            }
            while besti + bestsize < ahi
                && bestj + bestsize < bhi
                && !popular.contains(&bc[bestj + bestsize])
                && ac[besti + bestsize] == bc[bestj + bestsize]
            {
                bestsize += 1;
            }
            (besti, bestj, bestsize)
        };

    let mut queue = vec![(0usize, ac.len(), 0usize, bc.len())];
    let mut matches = 0usize;
    while let Some((alo, ahi, blo, bhi)) = queue.pop() {
        let (i, j, k) = find_longest_match(alo, ahi, blo, bhi);
        if k > 0 {
            matches += k;
            if alo < i && blo < j {
                queue.push((alo, i, blo, j));
            }
            if i + k < ahi && j + k < bhi {
                queue.push((i + k, ahi, j + k, bhi));
            }
        }
    }
    (2.0 * matches as f64) / (total as f64)
}

pub fn title_similarity(a: &str, b: &str) -> f64 {
    let na = normalize_title(a);
    let nb = normalize_title(b);
    if na.is_empty() || nb.is_empty() {
        return 0.0;
    }
    if na == nb {
        return 1.0;
    }
    sequence_matcher_ratio(&na, &nb)
}

pub fn surname(display_name: &str) -> String {
    let folded = ascii_fold(display_name);
    let mut name = folded.trim();
    if name.is_empty() {
        return String::new();
    }
    if let Some((before, _)) = name.split_once(',') {
        name = before;
    }
    let last = name.split_whitespace().last().unwrap_or("");
    last.chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect::<String>()
        .to_ascii_lowercase()
}

pub fn validate_key(key: &str) -> PaperResult<String> {
    let trimmed = key.trim();
    if !re_key().is_match(trimmed) {
        let preview: String = trimmed.chars().take(80).collect();
        return Err(PaperError::build_error(
            "invalid_key",
            format!("Cite key '{preview}' is invalid; use 1-64 chars of A-Za-z0-9:_./-"),
        ));
    }
    Ok(trimmed.to_owned())
}

fn is_stop_word(token: &str) -> bool {
    matches!(
        token,
        "a" | "an"
            | "the"
            | "of"
            | "on"
            | "for"
            | "and"
            | "in"
            | "with"
            | "to"
            | "via"
            | "by"
            | "from"
            | "at"
            | "is"
            | "are"
    )
}

fn value_as_string(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => {
            if *b {
                "True".to_owned()
            } else {
                "False".to_owned()
            }
        }
        Some(other) => other.to_string(),
    }
}

pub fn propose_key(work: &Value) -> String {
    let first_author = work
        .get("authors")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .map(|v| value_as_string(Some(v)))
        .filter(|s| !s.is_empty());
    let sn = match first_author {
        Some(a) => surname(&a),
        None => "work".to_owned(),
    };
    let year = match work.get("year") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(false)) => String::new(),
        Some(other) => other.to_string(),
    };
    let title_ascii = ascii_fold(&value_as_string(work.get("title"))).to_ascii_lowercase();
    let mut word = String::new();
    for m in re_alnum_ascii().find_iter(&title_ascii) {
        let tok = m.as_str();
        if tok.len() >= 3 && !is_stop_word(tok) {
            word = tok.to_owned();
            break;
        }
    }
    let combined = format!("{sn}{year}{word}");
    let trimmed = combined.trim();
    let base = if trimmed.is_empty() { "work" } else { trimmed };
    base.chars().take(64).collect()
}

pub fn rewrite_bibtex_key(bibtex: &str, new_key: &str) -> PaperResult<String> {
    let Some(cap) = re_bib_head().captures(bibtex) else {
        return Err(PaperError::build_error(
            "bibtex_invalid",
            "Fetched BibTeX has no entry head",
        ));
    };
    let m = cap.get(2).unwrap();
    let mut out = String::with_capacity(bibtex.len() + new_key.len());
    out.push_str(&bibtex[..m.start()]);
    out.push_str(new_key);
    out.push_str(&bibtex[m.end()..]);
    Ok(out)
}

pub fn bibtex_key_of(bibtex: &str) -> String {
    re_bib_head()
        .captures(bibtex)
        .and_then(|c| c.get(2))
        .map(|m| m.as_str().to_owned())
        .unwrap_or_default()
}

pub fn normalize_work(work: &Value) -> Value {
    let openalex_url = value_as_string(work.get("id"));
    let openalex_id = openalex_url
        .rsplit_once('/')
        .map(|(_, tail)| tail)
        .unwrap_or(&openalex_url)
        .to_owned();

    let raw_doi = value_as_string(work.get("doi"));
    let doi = raw_doi
        .strip_prefix("https://doi.org/")
        .unwrap_or(&raw_doi)
        .to_owned();

    let title = value_as_string(work.get("display_name"));

    let mut authors = Vec::new();
    if let Some(arr) = work.get("authorships").and_then(Value::as_array) {
        for authorship in arr.iter().take(MAX_AUTHORS) {
            if let Some(name) = authorship
                .get("author")
                .and_then(|a| a.get("display_name"))
                .filter(|v| !v.is_null())
            {
                let s = value_as_string(Some(name));
                if !s.is_empty() {
                    authors.push(Value::String(s));
                }
            }
        }
    }

    let year = match work.get("publication_year") {
        None | Some(Value::Null) => Value::String(String::new()),
        Some(Value::String(s)) if s.is_empty() => Value::String(String::new()),
        Some(Value::Number(n)) if n.as_i64() == Some(0) => Value::String(String::new()),
        Some(v) => v.clone(),
    };

    let mut venue = work
        .get("primary_location")
        .and_then(|l| l.get("source"))
        .and_then(|s| s.get("display_name"))
        .map(|v| value_as_string(Some(v)))
        .unwrap_or_default();
    if venue.is_empty() {
        venue = work
            .get("host_venue")
            .and_then(|h| h.get("display_name"))
            .map(|v| value_as_string(Some(v)))
            .unwrap_or_default();
    }

    let cited_by_count = work
        .get("cited_by_count")
        .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
        .unwrap_or(0);
    let is_retracted = work
        .get("is_retracted")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let oa_pdf = work
        .get("best_oa_location")
        .and_then(|b| b.get("pdf_url"))
        .map(|v| value_as_string(Some(v)))
        .filter(|s| !s.is_empty())
        .or_else(|| {
            work.get("open_access")
                .and_then(|o| o.get("oa_url"))
                .map(|v| value_as_string(Some(v)))
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_default();

    let mut obj = Map::new();
    obj.insert("openalex_id".into(), Value::String(openalex_id));
    obj.insert("doi".into(), Value::String(doi));
    obj.insert("title".into(), Value::String(title));
    obj.insert("authors".into(), Value::Array(authors));
    obj.insert("year".into(), year);
    obj.insert("venue".into(), Value::String(venue));
    obj.insert("cited_by_count".into(), json!(cited_by_count));
    obj.insert("is_retracted".into(), Value::Bool(is_retracted));
    obj.insert("oa_pdf_url".into(), Value::String(oa_pdf));
    let val = Value::Object(obj);
    let key = propose_key(&val);
    let mut final_obj = match val {
        Value::Object(m) => m,
        _ => unreachable!(),
    };
    final_obj.insert("bibtex_key".into(), Value::String(key));
    Value::Object(final_obj)
}

pub fn identifier_kind(identifier: &str) -> PaperResult<(String, String)> {
    let mut ident = identifier.trim();
    let lower = ident.to_ascii_lowercase();
    for prefix in ["https://doi.org/", "http://doi.org/", "doi:"] {
        if lower.starts_with(prefix) {
            ident = &ident[prefix.len()..];
            break;
        }
    }
    if let Some(cap) = re_openalex_id().captures(ident) {
        return Ok(("openalex".to_owned(), cap[1].to_ascii_uppercase()));
    }
    if let Some(cap) = re_arxiv_citation().captures(ident) {
        return Ok(("doi".to_owned(), format!("10.48550/arXiv.{}", &cap[1])));
    }
    if ident.contains('/') && re_doi_prefix().is_match(ident) {
        return Ok(("doi".to_owned(), ident.to_owned()));
    }
    let preview: String = ident.chars().take(120).collect();
    Err(PaperError::build_error(
        "citation_query",
        format!(
            "Cannot resolve identifier '{preview}': pass a DOI, OpenAlex ID (W…), or arXiv ID (NNNN.NNNNN)"
        ),
    ))
}

pub fn escape_bibtex_field(value: &str) -> String {
    re_ws()
        .replace_all(value, " ")
        .replace(['{', '}'], "")
        .trim()
        .to_owned()
}

pub fn synthesize_bibtex(work: &Value, raw_type: &str) -> (String, String) {
    let rt = raw_type.to_ascii_lowercase();
    let entry_type = match rt.as_str() {
        "book" | "monograph" | "reference-book" => "book",
        "article"
        | "preprint"
        | "proceedings-article"
        | "journal-article"
        | "book-chapter"
        | "" => "article",
        _ => "misc",
    };
    let mut fields: Vec<(&str, String)> = Vec::new();
    if let Some(arr) = work.get("authors").and_then(Value::as_array) {
        let names: Vec<String> = arr
            .iter()
            .map(|a| escape_bibtex_field(&value_as_string(Some(a))))
            .collect();
        if !names.is_empty() {
            fields.push(("author", names.join(" and ")));
        }
    }
    let title = value_as_string(work.get("title"));
    if !title.is_empty() {
        fields.push(("title", escape_bibtex_field(&title)));
    }
    let year = match work.get("year") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) if n.as_i64() != Some(0) => n.to_string(),
        _ => String::new(),
    };
    if !year.is_empty() {
        fields.push(("year", year));
    }
    let venue = value_as_string(work.get("venue"));
    if !venue.is_empty() {
        let fname = if entry_type == "book" {
            "booktitle"
        } else {
            "journal"
        };
        fields.push((fname, escape_bibtex_field(&venue)));
    }
    let doi = value_as_string(work.get("doi"));
    if !doi.is_empty() {
        fields.push(("doi", escape_bibtex_field(&doi)));
    }
    let url = value_as_string(work.get("oa_pdf_url"));
    if !url.is_empty() {
        fields.push(("url", escape_bibtex_field(&url)));
    }
    let key = propose_key(work);
    let body = fields
        .iter()
        .map(|(n, v)| format!("  {n} = {{{v}}}"))
        .collect::<Vec<_>>()
        .join(",\n");
    (format!("@{entry_type}{{{key},\n{body}\n}}"), key)
}

fn balanced_end_bytes(text: &str, start_byte: usize, max_chars: usize, opener: char) -> usize {
    let closer = if opener == '{' { '}' } else { ')' };
    let cap_byte = slice_chars_end(text, start_byte, max_chars);
    let mut depth = 1i32;
    for (rel_idx, ch) in text[start_byte..cap_byte].char_indices() {
        if ch == opener {
            depth += 1;
        } else if ch == closer {
            depth -= 1;
            if depth == 0 {
                return start_byte + rel_idx + ch.len_utf8();
            }
        }
    }
    cap_byte
}

fn extract_field_value(body: &str, end_byte: usize, token: &str) -> String {
    if end_byte > body.len() {
        return String::new();
    }
    if token == "{" {
        let end = balanced_end_bytes(body, end_byte, 4096, '{');
        let slice_end = if end > end_byte {
            // drop the closing '}' if balanced_end_bytes ended on '}'
            let prev = body[end_byte..end]
                .char_indices()
                .next_back()
                .map(|(i, _)| end_byte + i)
                .unwrap_or(end_byte);
            prev
        } else {
            end_byte
        };
        return body[end_byte..slice_end].chars().take(2000).collect();
    }
    if token == "\"" {
        return match body[end_byte..].find('"') {
            Some(rel) => body[end_byte..end_byte + rel].chars().take(2000).collect(),
            None => String::new(),
        };
    }
    let mut stop = body.len();
    for (rel, ch) in body[end_byte..].char_indices() {
        if matches!(ch, ',' | '\n' | '}') {
            stop = end_byte + rel;
            break;
        }
    }
    body[end_byte..stop].trim().chars().take(64).collect()
}

pub fn collect_bib_entries(bib_text: &str, source_file: &str) -> Vec<Value> {
    let (heads, _) = parse_bib_entries(bib_text, MAX_BIB_ENTRIES);
    let wanted: HashMap<&str, usize> = heads.iter().map(|e| (e.key.as_str(), e.line)).collect();
    let mut found: HashMap<String, Value> = HashMap::new();

    for cap in re_entry_head_no_ws().captures_iter(bib_text) {
        let entry_type = cap[1].to_ascii_lowercase();
        if matches!(entry_type.as_str(), "comment" | "preamble" | "string") {
            continue;
        }
        let m_full = cap.get(0).unwrap();
        let search_end = slice_chars_end(bib_text, m_full.end(), 300);
        let Some(rel_comma) = bib_text[m_full.end()..search_end].find(',') else {
            continue;
        };
        let comma = m_full.end() + rel_comma;
        let key = bib_text[m_full.end()..comma].trim();
        let Some(&line_no) = wanted.get(key) else {
            continue;
        };
        if found.contains_key(key) {
            continue;
        }
        let opener = bib_text[..m_full.end()].chars().next_back().unwrap_or('{');
        let end = balanced_end_bytes(bib_text, m_full.end(), 65536, opener);
        let body = if comma < end {
            &bib_text[comma + 1..end]
        } else {
            ""
        };
        let mut fields: HashMap<String, String> = HashMap::new();
        for fcap in re_field_head().captures_iter(body) {
            let name = fcap[1].to_ascii_lowercase();
            fields.entry(name).or_insert_with(|| {
                let token = &fcap[2];
                extract_field_value(body, fcap.get(0).unwrap().end(), token)
            });
        }
        let author_raw = fields.get("author").map(String::as_str).unwrap_or("");
        let authors: Vec<String> = re_and_split()
            .split(author_raw)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        let first_author = authors.first().cloned().unwrap_or_default();
        found.insert(
            key.to_owned(),
            json!({
                "key": key,
                "entry_type": entry_type,
                "line": line_no,
                "source_file": source_file,
                "doi": fields.get("doi").map(|s| s.trim()).unwrap_or(""),
                "title": fields.get("title").map(|s| s.trim()).unwrap_or(""),
                "author": first_author,
                "authors": authors,
                "year": fields.get("year").map(|s| s.trim()).unwrap_or(""),
            }),
        );
        if found.len() >= wanted.len() {
            break;
        }
    }

    heads
        .into_iter()
        .filter_map(|e| found.remove(&e.key))
        .collect()
}

pub fn round_n(val: f64, digits: i32) -> f64 {
    let factor = 10f64.powi(digits);
    (val * factor).round() / factor
}

pub fn classify_citation(entry: &Value, work: Option<&Value>, similarity: f64) -> Value {
    let entry_key = value_as_string(entry.get("key"));
    let entry_doi = value_as_string(entry.get("doi"));
    let sim_rounded = round_n(similarity, 3);
    let Some(w) = work else {
        return json!({
            "key": entry_key,
            "status": "not_found",
            "evidence": {
                "matched_title": "",
                "matched_year": "",
                "matched_venue": "",
                "matched_authors": [],
                "doi": entry_doi,
                "openalex_id": "",
                "similarity": sim_rounded,
            }
        });
    };
    let normalized = normalize_work(w);
    let norm_title = value_as_string(normalized.get("title"));
    let norm_venue = value_as_string(normalized.get("venue"));
    let norm_doi = value_as_string(normalized.get("doi"));
    let norm_authors = normalized
        .get("authors")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let norm_year = normalized.get("year").cloned().unwrap_or(json!(""));
    let is_retracted = normalized
        .get("is_retracted")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let matched_title: String = norm_title.chars().take(300).collect();
    let matched_venue: String = norm_venue.chars().take(200).collect();
    let final_doi = if !norm_doi.is_empty() {
        norm_doi
    } else {
        entry_doi
    };

    let status = if is_retracted {
        "retracted"
    } else {
        let entry_title = value_as_string(entry.get("title"));
        let title_ok = entry_title.is_empty() || similarity >= SIMILARITY_THRESHOLD;

        let entry_year_str = value_as_string(entry.get("year"));
        let norm_year_str = value_as_string(Some(&norm_year));
        let year_ok = if !entry_year_str.is_empty() && !norm_year_str.is_empty() {
            let ey: String = entry_year_str.chars().take(4).collect();
            match (ey.parse::<i64>(), norm_year_str.parse::<i64>()) {
                (Ok(a), Ok(b)) => (a - b).abs() <= YEAR_TOLERANCE,
                _ => false,
            }
        } else {
            true
        };

        let entry_author = value_as_string(entry.get("author"));
        let author_ok = if entry_author.is_empty() || norm_authors.is_empty() {
            true
        } else {
            let first_norm = value_as_string(norm_authors.first());
            surname(&entry_author) == surname(&first_norm)
        };

        if title_ok && year_ok && author_ok {
            "verified"
        } else {
            "mismatch"
        }
    };

    json!({
        "key": entry_key,
        "status": status,
        "evidence": {
            "matched_title": matched_title,
            "matched_year": norm_year,
            "matched_venue": matched_venue,
            "matched_authors": norm_authors,
            "doi": final_doi,
            "openalex_id": value_as_string(normalized.get("openalex_id")),
            "similarity": sim_rounded,
        }
    })
}

pub fn crossref_item_to_work(item: &Value) -> Value {
    let title = match item.get("title") {
        Some(Value::Array(arr)) => arr
            .first()
            .map(|v| value_as_string(Some(v)))
            .unwrap_or_default(),
        other => value_as_string(other),
    };
    let mut year: Value = Value::String(String::new());
    for field in ["published-print", "published-online", "issued", "created"] {
        if let Some(first_part) = item
            .get(field)
            .and_then(|f| f.get("date-parts"))
            .and_then(Value::as_array)
            .and_then(|outer| outer.first())
            .and_then(Value::as_array)
            .and_then(|inner| inner.first())
        {
            let s = value_as_string(Some(first_part));
            if !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()) {
                if let Ok(y) = s.parse::<i64>() {
                    year = json!(y);
                    break;
                }
            }
        }
    }
    let mut authorships = Vec::new();
    if let Some(arr) = item.get("author").and_then(Value::as_array) {
        for author in arr.iter().take(MAX_AUTHORS) {
            if !author.is_object() {
                continue;
            }
            let given = value_as_string(author.get("given")).trim().to_owned();
            let family = {
                let f = value_as_string(author.get("family"));
                if !f.trim().is_empty() {
                    f.trim().to_owned()
                } else {
                    value_as_string(author.get("name")).trim().to_owned()
                }
            };
            let full_raw = format!("{given} {family}");
            let full = if !full_raw.trim().is_empty() {
                full_raw.trim().to_owned()
            } else {
                family
            };
            if !full.is_empty() {
                authorships.push(json!({"author": {"display_name": full}}));
            }
        }
    }
    let venue = match item.get("container-title") {
        Some(Value::Array(arr)) => arr
            .first()
            .map(|v| value_as_string(Some(v)))
            .unwrap_or_default(),
        other => value_as_string(other),
    };
    let retracted = item
        .get("update-to")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter().any(|u| {
                u.is_object()
                    && value_as_string(u.get("type"))
                        .to_ascii_lowercase()
                        .contains("retract")
            })
        })
        .unwrap_or(false);
    let doi = value_as_string(item.get("DOI")).trim().to_owned();
    let doi_url = if doi.is_empty() {
        String::new()
    } else {
        format!("https://doi.org/{doi}")
    };
    json!({
        "id": "",
        "doi": doi_url,
        "display_name": title,
        "authorships": authorships,
        "publication_year": year,
        "primary_location": {"source": {"display_name": venue}},
        "is_retracted": retracted,
    })
}

pub fn bibliography_status_from_sources(sources: &[(String, String)], bib_rel: &str) -> Value {
    let stem = if bib_rel.to_ascii_lowercase().ends_with(".bib") {
        &bib_rel[..bib_rel.len() - 4]
    } else {
        bib_rel
    };
    let basename = stem.rsplit_once('/').map(|(_, b)| b).unwrap_or(stem);
    let filename = bib_rel.rsplit_once('/').map(|(_, b)| b).unwrap_or(bib_rel);

    for (tex_rel, source_text) in sources {
        let text = strip_tex_comments(source_text);
        for cap in re_bibliography().captures_iter(&text) {
            let stems: Vec<&str> = cap[1].split(',').map(str::trim).collect();
            if stems.contains(&stem) || stems.contains(&basename) {
                return json!({
                    "referenced": true,
                    "via": "bibliography",
                    "file": tex_rel,
                    "bib": bib_rel,
                });
            }
        }
        for cap in re_addbibresource().captures_iter(&text) {
            let names: Vec<&str> = cap[1].split(',').map(str::trim).collect();
            if names.contains(&bib_rel) || names.contains(&filename) {
                return json!({
                    "referenced": true,
                    "via": "addbibresource",
                    "file": tex_rel,
                    "bib": bib_rel,
                });
            }
        }
    }
    json!({
        "referenced": false,
        "via": Value::Null,
        "file": "",
        "bib": bib_rel,
    })
}

pub fn plan_append_bib_entries(
    existing_text: &str,
    entries: &[(String, String)],
    max_entries: usize,
    max_bytes: usize,
) -> PaperResult<Value> {
    let (parsed_heads, _) = parse_bib_entries(existing_text, max_entries.max(MAX_BIB_ENTRIES));
    let mut existing_keys: HashSet<String> = parsed_heads.into_iter().map(|e| e.key).collect();
    let mut existing_dois: HashSet<String> = collect_bib_entries(existing_text, "")
        .into_iter()
        .filter_map(|row| {
            let d = value_as_string(row.get("doi"));
            if d.is_empty() {
                None
            } else {
                Some(d.to_ascii_lowercase())
            }
        })
        .collect();

    let mut added: Vec<String> = Vec::new();
    let mut skipped: Vec<String> = Vec::new();
    let mut blocks: Vec<String> = Vec::new();
    let mut total_entries = existing_keys.len();

    for (bibtex, key) in entries {
        validate_key(key)?;
        let mut doi = String::new();
        for fcap in re_field_head().captures_iter(bibtex) {
            if fcap[1].eq_ignore_ascii_case("doi") {
                doi = extract_field_value(bibtex, fcap.get(0).unwrap().end(), &fcap[2])
                    .trim()
                    .to_ascii_lowercase();
                break;
            }
        }
        if existing_keys.contains(key) || (!doi.is_empty() && existing_dois.contains(&doi)) {
            skipped.push(key.clone());
            continue;
        }
        total_entries += 1;
        if total_entries > max_entries {
            return Err(PaperError::build_error(
                "bib_limit",
                format!("Appending would exceed the {max_entries}-entry .bib cap"),
            ));
        }
        let block = bibtex.trim();
        if !re_bib_head().is_match(block) {
            return Err(PaperError::build_error(
                "bibtex_invalid",
                format!("Entry {key} has no parseable BibTeX head"),
            ));
        }
        blocks.push(block.to_owned());
        existing_keys.insert(key.clone());
        if !doi.is_empty() {
            existing_dois.insert(doi);
        }
        added.push(key.clone());
    }

    if added.is_empty() {
        return Ok(json!({
            "added": added,
            "skipped": skipped,
            "addition": "",
        }));
    }

    let prefix = if !existing_text.is_empty() && !existing_text.ends_with('\n') {
        "\n"
    } else {
        ""
    };
    let addition = format!("{prefix}\n{}\n", blocks.join("\n\n"));
    if existing_text.len() + addition.len() > max_bytes {
        return Err(PaperError::build_error(
            "bib_limit",
            "Appending would exceed the 4 MiB .bib cap",
        ));
    }

    Ok(json!({
        "added": added,
        "skipped": skipped,
        "addition": addition,
    }))
}

pub fn plan_insert_cite(
    tex_text: &str,
    rel_path: &str,
    anchor: &str,
    key: &str,
    position: &str,
) -> PaperResult<Value> {
    validate_key(key)?;
    let rel = rel_path.replace('\\', "/");
    let rel = rel.trim_start_matches('/');
    let rel_lower = rel.to_ascii_lowercase();
    if !rel_lower.ends_with(".tex") && !rel_lower.ends_with(".ltx") {
        let preview: String = rel.chars().take(160).collect();
        return Err(PaperError::build_error(
            "source_path",
            format!("Citation target '{preview}' is not a .tex file"),
        ));
    }
    let anchor_len = anchor.chars().count();
    if !(MIN_ANCHOR_CHARS..=MAX_ANCHOR_CHARS).contains(&anchor_len) {
        return Err(PaperError::build_error(
            "anchor_not_found",
            format!("Anchor must be {MIN_ANCHOR_CHARS}-{MAX_ANCHOR_CHARS} characters"),
        ));
    }
    let occurrences = tex_text.matches(anchor).count();
    if occurrences == 0 {
        return Err(PaperError::build_error(
            "anchor_not_found",
            format!("Anchor text does not appear in {rel}"),
        ));
    }
    if occurrences > 1 {
        return Err(PaperError::build_error(
            "anchor_ambiguous",
            format!(
                "Anchor text appears {occurrences} times in {rel}; pass a longer, unique anchor"
            ),
        ));
    }
    let pos_norm = if position.eq_ignore_ascii_case("before") {
        "before"
    } else {
        "after"
    };
    let at = tex_text.find(anchor).unwrap();
    let neighborhood = if pos_norm == "after" {
        let end = slice_chars_end(tex_text, at + anchor.len(), 160);
        &tex_text[at..end]
    } else {
        // Walk back up to 160 chars before `at`
        let start = tex_text[..at]
            .char_indices()
            .rev()
            .nth(159)
            .map(|(i, _)| i)
            .unwrap_or(0);
        &tex_text[start..at + anchor.len()]
    };
    let key_pat = format!(
        r"\\cite\w*\s*(?:\[[^\]]*\])*\s*\{{[^}}]*\b{}\b",
        regex::escape(key)
    );
    if Regex::new(&key_pat)
        .map(|re| re.is_match(neighborhood))
        .unwrap_or(false)
    {
        return Ok(json!({
            "already_cited": true,
            "path": rel,
            "key": key,
            "replace": "",
        }));
    }
    let citation = format!("\\cite{{{key}}}");
    let replace = if pos_norm == "after" {
        format!("{anchor}{citation}")
    } else {
        format!("{citation}{anchor}")
    };
    Ok(json!({
        "already_cited": false,
        "path": rel,
        "key": key,
        "replace": replace,
    }))
}

/// Source-level citation/reference audit (`lib/paper/builds/citation_audit.py`).
pub fn audit_citations_from_texts(
    tex_files: &[(String, String)],
    bib_files: &[(String, String)],
    existing: &[Value],
) -> Vec<Value> {
    if tex_files.is_empty() && bib_files.is_empty() {
        return Vec::new();
    }
    let mut reported: HashSet<String> = HashSet::new();
    for row in existing {
        let msg = row.get("message").and_then(Value::as_str).unwrap_or("");
        if let Some(c) = re_log_citation().captures(msg) {
            reported.insert(c[1].to_owned());
        }
        if let Some(c) = re_log_reference().captures(msg) {
            reported.insert(c[1].to_owned());
        }
    }

    let mut cites: BTreeMap<String, (String, usize)> = BTreeMap::new();
    let mut refs: BTreeMap<String, (String, usize)> = BTreeMap::new();
    let mut labels: HashSet<String> = HashSet::new();
    let mut bib_keys: HashMap<String, (String, usize)> = HashMap::new();
    let mut duplicates: Vec<(String, String, usize)> = Vec::new();

    for (path, raw) in tex_files {
        let text = strip_tex_comments(raw);
        for cap in re_cite().captures_iter(&text) {
            let line = text[..cap.get(0).unwrap().start()]
                .bytes()
                .filter(|&b| b == b'\n')
                .count()
                + 1;
            for part in cap[1].split(',') {
                let k = part.trim();
                if !k.is_empty() && k.chars().count() <= 256 {
                    cites
                        .entry(k.to_owned())
                        .or_insert_with(|| (path.clone(), line));
                }
            }
        }
        for cap in re_ref().captures_iter(&text) {
            let line = text[..cap.get(0).unwrap().start()]
                .bytes()
                .filter(|&b| b == b'\n')
                .count()
                + 1;
            for part in cap[1].split(',') {
                let k = part.trim();
                if !k.is_empty() && k.chars().count() <= 256 && !re_macro_param().is_match(k) {
                    refs.entry(k.to_owned())
                        .or_insert_with(|| (path.clone(), line));
                }
            }
        }
        for cap in re_label().captures_iter(&text) {
            labels.insert(cap[1].to_owned());
        }
    }

    for (path, raw) in bib_files {
        let (entries, repeated) = parse_bib_entries(raw, MAX_BIB_ENTRIES);
        for entry in entries {
            bib_keys
                .entry(entry.key)
                .or_insert_with(|| (path.clone(), entry.line));
        }
        for key in repeated {
            let (first_path, first_line) = bib_keys
                .get(&key)
                .cloned()
                .unwrap_or_else(|| (path.clone(), 0));
            duplicates.push((key, first_path, first_line));
        }
    }

    if cites.is_empty() && refs.is_empty() && bib_files.is_empty() {
        return Vec::new();
    }

    let make_row =
        |severity: &str, code: &str, message: String, file: &str, line: Option<usize>| {
            let msg: String = message.chars().take(2000).collect();
            let f: String = file.chars().take(512).collect();
            json!({
                "severity": severity,
                "code": code,
                "message": msg,
                "file": f,
                "line": line,
            })
        };

    let mut rows = Vec::new();
    if !bib_files.is_empty() {
        for (key, (path, line)) in &cites {
            if !bib_keys.contains_key(key) && key != "*" && !reported.contains(key) {
                rows.push(make_row(
                    "warning",
                    "undefined_citation",
                    format!("Citation '{key}' has no entry in any .bib file"),
                    path,
                    Some(*line),
                ));
            }
        }
        for (key, path, line) in duplicates.iter().take(8) {
            rows.push(make_row(
                "warning",
                "duplicate_bib_key",
                format!("BibTeX key '{key}' is defined more than once"),
                path,
                if *line == 0 { None } else { Some(*line) },
            ));
        }
        let unused_count = if cites.contains_key("*") {
            0
        } else {
            bib_keys.keys().filter(|k| !cites.contains_key(*k)).count()
        };
        if unused_count > 0 {
            rows.push(make_row(
                "warning",
                "unused_bib_entries",
                format!(
                    "{unused_count} of {} .bib entries are never cited",
                    bib_keys.len()
                ),
                "",
                None,
            ));
        }
    } else if !cites.is_empty() {
        rows.push(make_row(
            "warning",
            "missing_bibliography",
            format!(
                "Sources cite {} key(s) but no .bib file is part of the project",
                cites.len()
            ),
            "",
            None,
        ));
    }

    for (key, (path, line)) in &refs {
        if !labels.contains(key) && !reported.contains(key) {
            rows.push(make_row(
                "warning",
                "undefined_reference",
                format!("Reference '{key}' has no matching \\label"),
                path,
                Some(*line),
            ));
        }
    }

    rows.truncate(AUDIT_MAX_ROWS);
    rows
}

// ── arXiv ID extraction, normalization, HTML title scraping & reranking ────

fn re_arxiv_modern() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(\d{4}\.\d{4,5})(v\d+)?$").unwrap())
}

fn re_arxiv_legacy() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^([a-z-]+/\d{7})(v\d+)?$").unwrap())
}

fn re_arxiv_prefixed() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^arxiv\s*:\s*([a-z-]+/\d{7}|\d{4}\.\d{4,5})(v\d+)?$").unwrap()
    })
}

fn re_arxiv_url_modern() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"arxiv\.org/(?:abs|pdf)/(\d{4}\.\d{4,5}(?:v\d+)?)").unwrap())
}

fn re_arxiv_url_legacy() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"arxiv\.org/(?:abs|pdf)/([a-z-]+/\d{7}(?:v\d+)?)").unwrap())
}

fn re_trailing_version() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)v\d+$").unwrap())
}

pub fn extract_arxiv_id(url_or_id: &str) -> Option<String> {
    let s = url_or_id.trim();
    if let Some(c) = re_arxiv_modern().captures(s) {
        return Some(format!(
            "{}{}",
            &c[1],
            c.get(2).map(|m| m.as_str()).unwrap_or("")
        ));
    }
    if let Some(c) = re_arxiv_legacy().captures(s) {
        return Some(format!(
            "{}{}",
            &c[1],
            c.get(2).map(|m| m.as_str()).unwrap_or("")
        ));
    }
    if let Some(c) = re_arxiv_prefixed().captures(s) {
        return Some(format!(
            "{}{}",
            &c[1],
            c.get(2).map(|m| m.as_str()).unwrap_or("")
        ));
    }
    if let Some(c) = re_arxiv_url_modern().captures(s) {
        return Some(c[1].to_owned());
    }
    if let Some(c) = re_arxiv_url_legacy().captures(s) {
        return Some(c[1].to_owned());
    }
    None
}

pub fn normalize_arxiv_id(value: &Value) -> String {
    let text_opt: Option<&str> = match value {
        Value::String(s) => Some(s.as_str()),
        Value::Object(map) => ["arxiv_id", "id", "paper"].iter().find_map(|k| {
            map.get(*k)
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
        }),
        _ => None,
    };
    let Some(text) = text_opt else {
        return String::new();
    };
    let Some(extracted) = extract_arxiv_id(text) else {
        return String::new();
    };
    re_trailing_version()
        .replace(&extracted, "")
        .trim()
        .to_owned()
}

pub fn validate_arxiv_free_text_query(query: &str) -> PaperResult<()> {
    if re_fielded_syntax().is_match(query) {
        let preview: String = query.chars().take(120).collect();
        return Err(PaperError::arxiv_query_syntax_error(format!(
            "search_arxiv() takes FREE TEXT, got built arXiv syntax: '{preview}'. Sanitizing it here would strip the field structure and silently return wrong papers. Use tofu_search.search.vertical.arxiv.search_by_query(identity_terms, domain_terms, field=...) to pass legs as parameters instead."
        )));
    }
    Ok(())
}

pub fn strip_arxiv_text(s: &str) -> String {
    re_ws().replace_all(s.trim(), " ").into_owned()
}

pub fn arxiv_token_set(s: &str) -> HashSet<String> {
    let lower = s.to_ascii_lowercase();
    re_alnum_ascii()
        .find_iter(&lower)
        .map(|m| m.as_str().to_owned())
        .collect()
}

pub fn rerank_by_title(query: &str, results: &[Value]) -> Vec<Value> {
    let qt = arxiv_token_set(query);
    if qt.is_empty() {
        return results.to_vec();
    }
    let q_lower = query.to_lowercase();
    let mut indexed: Vec<(usize, usize, &Value)> = results
        .iter()
        .enumerate()
        .map(|(idx, r)| {
            let title = r.get("title").and_then(Value::as_str).unwrap_or("");
            let overlap = qt.intersection(&arxiv_token_set(title)).count();
            let exact = usize::from(title.to_lowercase().contains(&q_lower)) * 2;
            (overlap + exact, idx, r)
        })
        .collect();
    indexed.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    indexed.into_iter().map(|(_, _, r)| r.clone()).collect()
}

fn html_unescape_basic(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        if let Some(semi) = after.find(';') {
            let entity = &after[..semi];
            let decoded = match entity {
                "amp" => Some("&".to_owned()),
                "lt" => Some("<".to_owned()),
                "gt" => Some(">".to_owned()),
                "quot" => Some("\"".to_owned()),
                "apos" => Some("'".to_owned()),
                "nbsp" => Some("\u{00a0}".to_owned()),
                "ndash" => Some("\u{2013}".to_owned()),
                "mdash" => Some("\u{2014}".to_owned()),
                "lsquo" => Some("\u{2018}".to_owned()),
                "rsquo" => Some("\u{2019}".to_owned()),
                "ldquo" => Some("\u{201c}".to_owned()),
                "rdquo" => Some("\u{201d}".to_owned()),
                e if e.starts_with("#x") || e.starts_with("#X") => u32::from_str_radix(&e[2..], 16)
                    .ok()
                    .and_then(char::from_u32)
                    .map(|c| c.to_string()),
                e if e.starts_with('#') => e[1..]
                    .parse::<u32>()
                    .ok()
                    .and_then(char::from_u32)
                    .map(|c| c.to_string()),
                _ => None,
            };
            if let Some(val) = decoded {
                out.push_str(&val);
                rest = &after[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = after;
    }
    out.push_str(rest);
    out
}

fn re_meta_name_first() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"(?i)<meta[^>]+name=["']citation_title["'][^>]+content=["']([^"']+)["']"#)
            .unwrap()
    })
}

fn re_meta_content_first() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"(?i)<meta[^>]+content=["']([^"']+)["'][^>]+name=["']citation_title["']"#)
            .unwrap()
    })
}

fn re_html_title() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?is)<title>(.*?)</title>").unwrap())
}

fn re_bracket_prefix() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\s*\[[^\]]+\]\s*").unwrap())
}

pub fn extract_title_from_abs_html(body: &str) -> String {
    if let Some(c) = re_meta_name_first()
        .captures(body)
        .or_else(|| re_meta_content_first().captures(body))
    {
        return strip_arxiv_text(&html_unescape_basic(&c[1]));
    }
    if let Some(c) = re_html_title().captures(body) {
        let decoded = html_unescape_basic(&c[1]);
        let stripped = re_bracket_prefix().replace(&decoded, "");
        return strip_arxiv_text(&stripped);
    }
    String::new()
}

// ── Direct PDF URL helpers (`lib/paper/pdf_url.py`) ────────────────────────

pub fn looks_like_pdf_url(value: &Value) -> bool {
    let Some(s) = value.as_str() else {
        return false;
    };
    let candidate = s.trim();
    if candidate.is_empty() || candidate.chars().count() > PDF_URL_MAX_LEN {
        return false;
    }
    let Ok(parsed) = Url::parse(candidate) else {
        return false;
    };
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return false;
    }
    parsed.path().to_ascii_lowercase().ends_with(".pdf")
}

pub fn sanitized_url_basename(url_str: &str) -> String {
    let path = Url::parse(url_str)
        .map(|u| u.path().to_owned())
        .unwrap_or_default();
    let raw_base = path.rsplit('/').next().unwrap_or("");
    let decoded = percent_decode_str(raw_base).decode_utf8_lossy();
    let trimmed = decoded.trim();
    let mut base = if trimmed.is_empty() {
        "paper.pdf".to_owned()
    } else {
        trimmed.to_owned()
    };
    if !base.to_ascii_lowercase().ends_with(".pdf") {
        base.push_str(".pdf");
    }
    base.chars().take(200).collect()
}

fn re_pdf_cache_unsafe() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[^A-Za-z0-9._-]+").unwrap())
}

pub fn pdf_url_cache_name(url_str: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(url_str.trim().as_bytes());
    let digest: String = hex::encode(hasher.finalize()).chars().take(16).collect();
    let base = sanitized_url_basename(url_str);
    let suffix: String = re_pdf_cache_unsafe()
        .replace_all(&base, "_")
        .chars()
        .take(120)
        .collect();
    format!("pdfurl_{digest}_{suffix}")
}

pub fn title_from_pdf_url(url_str: &str) -> String {
    let base = sanitized_url_basename(url_str);
    let stem = if base.to_ascii_lowercase().ends_with(".pdf") {
        &base[..base.len() - 4]
    } else {
        &base
    };
    let cleaned = Regex::new(r"[_-]+")
        .unwrap()
        .replace_all(stem, " ")
        .trim()
        .to_owned();
    if cleaned.is_empty() {
        base
    } else {
        cleaned
    }
}
