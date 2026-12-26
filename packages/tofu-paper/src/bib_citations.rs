//! Pure-Rust BibTeX, DOI/OpenAlex/arXiv identifier normalization, citation
//! verification/classification, citation audit, and PDF-URL helpers.
//!
//! Replaces pure-domain logic in:
//!   - `packages/tofu-paper/src`
//!   - `packages/tofu-paper/src`
//!   - `packages/tofu-paper/src`
//!   - `packages/tofu-paper/src`
//!   - `packages/tofu-paper/src`

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::OnceLock;

use percent_encoding::percent_decode_str;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use unicode_normalization::{char::is_combining_mark, UnicodeNormalization};
use url::Url;

use crate::error::{PaperError, PaperResult};

pub const MAX_BIB_ENTRIES: usize = 4096;
pub const MAX_BIB_BYTES: usize = 4 * 1024 * 1024;
const MAX_AUTHORS: usize = 8;
const SIMILARITY_THRESHOLD: f64 = 0.85;
const YEAR_TOLERANCE: u64 = 1;
const MIN_ANCHOR_CHARS: usize = 4;
const MAX_ANCHOR_CHARS: usize = 300;
const PDF_URL_MAX_LEN: usize = 2000;
pub(crate) const AUDIT_MAX_ROWS: usize = 24;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BibEntry {
    pub key: String,
    pub entry_type: String,
    pub line: usize,
}

fn re_entry_head() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"@([A-Za-z]+)\s*[{(]").expect("static regex"))
}

fn re_bib_key_valid() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"^[^\s,\{\}@#%="()]+$"#).expect("static regex"))
}

fn re_key() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z0-9:_./-]{1,64}$").expect("static regex"))
}

fn re_arxiv_citation() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^(?:arxiv:)?(\d{4}\.\d{4,5})(v\d+)?$").expect("static regex")
    })
}

fn re_openalex_id() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i-u)^(?:https?://openalex\.org/)?(W[0-9]{1,12})$").expect("static regex")
    })
}

fn re_doi_prefix() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^10\.\d{4,9}/").expect("static regex"))
}

fn re_bib_head() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"@\s*([A-Za-z]+)\s*[{(]\s*([^,\s\}]{1,256})").expect("static regex")
    })
}

fn re_cite_command() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(concat!(
            // Consume TeX line breaks as pairs so the second slash cannot start a command.
            r"\\\\|\\(?:citeyear(?:par)?|[Cc]ite(?:p|t|alt|alp|author|num)?(?:\s*\*)?",
            r"|parencite|textcite|autocite|footcite|smartcite|supercite|nocite)",
        ))
        .expect("static regex")
    })
}

// A nested command's notes must close inside the outer note. Bounding each
// scan there avoids revisiting a long chain of following optional arguments.
fn after_citation_note(note: &str) -> Option<&str> {
    const MAX_NOTE_CHARS: usize = 200;
    let mut depth = 1;
    for (i, ch) in note.char_indices().take(MAX_NOTE_CHARS + 1) {
        match ch {
            '[' => depth += 1,
            ']' => depth -= 1,
            _ => continue,
        }
        if depth == 0 {
            return Some(&note[i + 1..]);
        }
    }
    None
}

fn citation_group(args: &str) -> Option<&str> {
    static KEYS: OnceLock<Regex> = OnceLock::new();
    let mut args = args.trim_start();
    while let Some(note) = args.strip_prefix('[') {
        args = after_citation_note(note)?.trim_start();
    }
    let keys = KEYS.get_or_init(|| Regex::new(r"^\{([^}]{1,2000})\}").expect("static regex"));
    Some(keys.captures(args)?.get(1)?.as_str())
}

// Notes and keys can extend past the command search window.
fn citation_groups(
    text: &str,
    window: std::ops::Range<usize>,
) -> impl Iterator<Item = (regex::Match<'_>, &str)> {
    re_cite_command()
        .find_iter(&text[..window.end])
        .filter(move |command| command.start() >= window.start && command.as_str() != r"\\")
        .filter_map(|command| Some((command, citation_group(&text[command.end()..])?)))
}

/// Require a printed citation, not a bibliography-only `\nocite` or an
/// empty/macro argument. Bibliography resolution belongs to the citation audit.
pub(crate) fn has_printed_citation(text: &str) -> bool {
    citation_groups(text, 0..text.len()).any(|(command, group)| {
        command.as_str() != r"\nocite"
            && group.split(',').map(str::trim).any(|key| {
                !key.is_empty()
                    && key != "*"
                    && key.chars().count() <= 256
                    && !key.contains(['\\', '{', '#'])
                    && !key.contains(char::is_whitespace)
            })
    })
}

/// Literal citation keys and their command's one-based line in comment-stripped TeX.
pub(crate) fn citation_keys(text: &str) -> impl Iterator<Item = (&str, usize)> {
    let mut line = 1;
    let mut previous = 0;
    citation_groups(text, 0..text.len()).flat_map(move |(command, group)| {
        line += text[previous..command.start()].matches('\n').count();
        previous = command.start();
        group
            .split(',')
            .map(str::trim)
            .filter(|key| {
                !key.is_empty() && key.chars().count() <= 256 && !re_macro_param().is_match(key)
            })
            .map(move |key| (key, line))
    })
}

fn re_label() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\label\s*\{([^}]{1,512})\}").expect("static regex"))
}

fn re_bibliography() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\bibliography\s*\{([^}]{1,512})\}").expect("static regex"))
}

fn re_addbibresource() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\\addbibresource(?:\[[^\]]{0,200}\])?\s*\{([^}]{1,512})\}")
            .expect("static regex")
    })
}

fn re_and_split() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\s+and\s+").expect("static regex"))
}

fn re_alnum_ascii() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[A-Za-z0-9]+").expect("static regex"))
}

fn re_ws() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\s+").expect("static regex"))
}

fn re_macro_param() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^#+[1-9]$").expect("static regex"))
}

fn re_log_citation() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"Citation `([^']+)'").expect("static regex"))
}

fn re_log_reference() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"Reference `([^']+)'").expect("static regex"))
}

fn re_fielded_syntax() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?:\b(?:ti|abs|au|cat|jr|rn|id|all)\s*:)|(?:\s(?:AND|OR|ANDNOT)\s)")
            .expect("static regex")
    })
}

/// Strip unescaped `%...` TeX comments while preserving line breaks.
pub fn strip_tex_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut i = 0;
    let mut escaped = false;
    while i < bytes.len() {
        if bytes[i] == b'%' && !escaped {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else {
            let Some(ch) = text[i..].chars().next() else {
                break;
            };
            // Only an odd run of backslashes escapes the following percent sign.
            escaped = ch == '\\' && !escaped;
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

/// Minimal, bounded BibTeX entry extraction (`packages/tofu-paper/src`).
pub fn parse_bib_entries(text: &str, max_entries: usize) -> (Vec<BibEntry>, Vec<String>) {
    let mut entries = Vec::new();
    let mut duplicates = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for record in bib_records(text) {
        let key = &record.entry.key;
        if !seen.insert(key.clone()) {
            if !duplicates.contains(key) {
                duplicates.push(key.clone());
            }
        } else {
            entries.push(record.entry);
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
    // ASCII-only folding can reduce unrelated titles to the same acronym.
    // Fold accents on Latin letters but retain marks such as Indic vowels.
    let mut title = String::with_capacity(text.len());
    let mut pending_space = false;
    let mut keep_marks = false;
    for ch in translate_ligatures(text).nfkd() {
        if is_combining_mark(ch) {
            if keep_marks {
                title.push(ch);
            }
        } else if ch.is_alphanumeric() {
            if pending_space {
                title.push(' ');
                pending_space = false;
            }
            title.extend(ch.to_lowercase());
            keep_marks = !ch.is_ascii();
        } else {
            pending_space = !title.is_empty();
            keep_marks = false;
        }
    }
    title.nfc().collect()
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
    let year = validate_bibtex_year(work.get("year"));
    let title_ascii = ascii_fold(&value_as_string(work.get("title"))).to_ascii_lowercase();
    let mut word = String::new();
    for m in re_alnum_ascii().find_iter(&title_ascii) {
        let tok = m.as_str();
        if tok.len() >= 3 && !is_stop_word(tok) {
            word = tok.to_owned();
            break;
        }
    }
    let combined: String = format!("{sn}{year}{word}")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | ':' | '.'))
        .collect();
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
    let Some(m) = cap.get(2) else {
        return Err(PaperError::build_error(
            "bibtex_invalid",
            "Fetched BibTeX has no entry key",
        ));
    };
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
    let openalex_id = re_openalex_id()
        .captures(&openalex_url)
        .map(|cap| cap[1].to_ascii_uppercase())
        .unwrap_or_default();

    let raw_doi = value_as_string(work.get("doi"));
    let doi = raw_doi
        .strip_prefix("https://doi.org/")
        .unwrap_or(&raw_doi)
        .to_owned();

    let title = value_as_string(work.get("display_name"));

    let mut authors = Vec::new();
    if let Some(arr) = work.get("authorships").and_then(Value::as_array) {
        for authorship in arr.iter().take(MAX_AUTHORS) {
            // Preserve positions. Dropping an unnamed author would promote a
            // later coauthor to first author during verification and insertion.
            let name = authorship
                .get("author")
                .and_then(|a| a.get("display_name"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim();
            authors.push(Value::String(name.to_owned()));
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
    let mut val = Value::Object(obj);
    let key = propose_key(&val);
    if let Value::Object(ref mut m) = val {
        m.insert("bibtex_key".into(), Value::String(key));
    }
    val
}

fn strip_doi_wrapper(identifier: &str) -> &str {
    let ident = identifier.trim();
    let lower = ident.to_ascii_lowercase();
    for prefix in ["https://doi.org/", "http://doi.org/", "doi:"] {
        if lower.starts_with(prefix) {
            return &ident[prefix.len()..];
        }
    }
    ident
}

pub fn identifier_kind(identifier: &str) -> PaperResult<(String, String)> {
    let ident = strip_doi_wrapper(identifier);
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
    let collapsed = re_ws().replace_all(value, " ");
    let trimmed = collapsed.trim();
    let chars: Vec<char> = trimmed.chars().collect();
    // Preserve balanced `{...}` groups (e.g. `{BERT}`, `M{\"u}ller`) while
    // stripping unmatched stray braces so a field can never close its enclosing
    // BibTeX delimiter.
    let mut keep_brace = vec![true; chars.len()];
    let mut open_stack: Vec<usize> = Vec::new();
    let mut backslashes = 0usize;
    for (idx, &ch) in chars.iter().enumerate() {
        let escaped = backslashes % 2 == 1;
        if ch == '\\' {
            backslashes += 1;
            continue;
        }
        backslashes = 0;
        if ch == '{' && !escaped {
            open_stack.push(idx);
        } else if ch == '}' && !escaped && open_stack.pop().is_none() {
            keep_brace[idx] = false;
        }
    }
    for unmatched in open_stack {
        keep_brace[unmatched] = false;
    }

    let mut out = String::with_capacity(trimmed.len() + 8);
    let mut out_backslashes = 0usize;
    for (idx, &ch) in chars.iter().enumerate() {
        if !keep_brace[idx] {
            continue;
        }
        let escaped = out_backslashes % 2 == 1;
        if ch == '\\' {
            out.push(ch);
            out_backslashes += 1;
            continue;
        }
        if matches!(ch, '%' | '&' | '#' | '_') && !escaped {
            out.push('\\');
        }
        out.push(ch);
        out_backslashes = 0;
    }
    // Never leave an unescaped trailing backslash that would escape the closing `}`.
    if out_backslashes % 2 == 1 {
        out.pop();
    }
    out.trim().to_owned()
}

fn escape_bibtex_identifier_field(value: &str) -> String {
    let collapsed = re_ws().replace_all(value, " ");
    let mut out: String = collapsed
        .trim()
        .chars()
        .filter(|&c| c != '{' && c != '}' && !c.is_control())
        .collect();
    let trailing_bs = out.chars().rev().take_while(|&c| c == '\\').count();
    if trailing_bs % 2 == 1 {
        out.pop();
    }
    out.trim().to_owned()
}

fn validate_bibtex_year(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.len() == 4
                && trimmed.bytes().all(|b| b.is_ascii_digit())
                && trimmed
                    .parse::<u32>()
                    .is_ok_and(|y| (1000..=9999).contains(&y))
            {
                trimmed.to_owned()
            } else {
                String::new()
            }
        }
        Some(Value::Number(n)) => match n.as_i64() {
            Some(y) if (1000..=9999).contains(&y) => y.to_string(),
            _ => String::new(),
        },
        _ => String::new(),
    }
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
        if !names.is_empty() && names.iter().all(|name| !name.is_empty()) {
            fields.push(("author", names.join(" and ")));
        }
    }
    let title = value_as_string(work.get("title"));
    if !title.is_empty() {
        fields.push(("title", escape_bibtex_field(&title)));
    }
    let year = validate_bibtex_year(work.get("year"));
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
        let clean_doi = escape_bibtex_identifier_field(&doi);
        if !clean_doi.is_empty() {
            fields.push(("doi", clean_doi));
        }
    }
    let url = value_as_string(work.get("oa_pdf_url"));
    if !url.is_empty() {
        let clean_url = escape_bibtex_identifier_field(&url);
        if !clean_url.is_empty() {
            fields.push(("url", clean_url));
        }
    }
    let key = propose_key(work);
    let body = fields
        .iter()
        .map(|(n, v)| format!("  {n} = {{{v}}}"))
        .collect::<Vec<_>>()
        .join(",\n");
    (format!("@{entry_type}{{{key},\n{body}\n}}"), key)
}

type BibFields<'a> = HashMap<&'static str, &'a str>;

fn read_bib_field<'a>(fields: &mut BibFields<'a>, name: &str, raw: &'a str) -> Option<()> {
    if name.is_empty() || name.chars().any(char::is_whitespace) {
        return None;
    }
    let Some(name) = ["doi", "title", "author", "year"]
        .into_iter()
        .find(|key| name.eq_ignore_ascii_case(key))
    else {
        return Some(());
    };
    let raw = raw.trim();
    let literal = raw
        .strip_prefix('{')
        .and_then(|s| s.strip_suffix('}'))
        .or_else(|| raw.strip_prefix('"').and_then(|s| s.strip_suffix('"')));
    let (value, limit) = literal.map_or((raw, 64), |s| (s.trim(), 2000));
    let end = slice_chars_end(value, 0, limit);
    // A prefix or an arbitrary choice of conflicting identifiers could
    // resolve to a different work. Do not fall back to a title-only lookup.
    if name == "doi" {
        let conflicting = fields.get(name).is_some_and(|prior| {
            !strip_doi_wrapper(prior).eq_ignore_ascii_case(strip_doi_wrapper(value))
        });
        if end < value.len() || conflicting {
            return None;
        }
    }
    fields.entry(name).or_insert(&value[..end]);
    Some(())
}

// Field names only have meaning between top-level separators. Notes, URLs
// and even titles can contain literal "doi = ..." text. Require the closing
// delimiter within the existing entry budget before trusting any fields.
fn bib_body<'a>(
    text: &'a str,
    head: regex::Match<'_>,
    directive: bool,
) -> Option<(usize, Option<BibFields<'a>>)> {
    let closer = if head.as_str().ends_with('{') {
        '}'
    } else {
        ')'
    };
    let body = &text[head.end()..];
    let mut fields = HashMap::new();
    let mut valid = true;
    let mut start = 0;
    let mut assignment = None;
    let mut depth = 0usize;
    let mut quoted = false;
    let mut backslashes = 0usize;
    for (i, ch) in body.char_indices().take(65_536) {
        let escaped = backslashes % 2 == 1;
        if ch == '\\' {
            backslashes += 1;
            continue;
        }
        backslashes = 0;
        match ch {
            '{' if !escaped => depth += 1,
            '}' if !escaped && depth > 0 => depth -= 1,
            '"' if depth == 0 && !(quoted && escaped) => quoted = !quoted,
            _ if depth > 0 || quoted => continue,
            '@' if !directive => return None,
            '=' if start > 0 && assignment.is_none() => assignment = Some(i),
            '=' => valid = false,
            _ if ch == ',' || ch == closer => {
                if let Some(eq) = assignment.take() {
                    valid &= read_bib_field(&mut fields, body[start..eq].trim(), &body[eq + 1..i])
                        .is_some();
                } else if start > 0 && !body[start..i].trim().is_empty() {
                    valid = false;
                }
                if ch == closer {
                    return Some((head.end() + i + 1, (valid && start > 0).then_some(fields)));
                }
                start = i + 1;
            }
            _ => {}
        }
    }
    None
}

struct BibRecord<'a> {
    entry: BibEntry,
    fields: Option<BibFields<'a>>,
    range: std::ops::Range<usize>,
}

// Advance past the whole body, even for directives and conflicting fields.
// A missing closer keeps the head for diagnostics and allows later recovery.
fn bib_records(text: &str) -> impl Iterator<Item = BibRecord<'_>> {
    let mut next = 0;
    let mut line = 1;
    let mut counted = 0;
    re_entry_head().captures_iter(text).filter_map(move |cap| {
        let head = cap.get_match();
        if head.start() < next {
            return None;
        }
        let entry_type = cap[1].to_ascii_lowercase();
        let directive = matches!(entry_type.as_str(), "comment" | "preamble" | "string");
        let (end, fields) = bib_body(text, head, directive).unwrap_or((head.end(), None));
        next = end;
        if directive {
            return None;
        }
        let body = text[head.end()..].trim_start();
        let (key, _) = body[..slice_chars_end(body, 0, 300)].split_once(',')?;
        let key = key.trim();
        if key.is_empty() || key.chars().count() > 256 || !re_bib_key_valid().is_match(key) {
            return None;
        }
        line += text[counted..head.start()]
            .bytes()
            .filter(|&b| b == b'\n')
            .count();
        counted = head.start();
        Some(BibRecord {
            entry: BibEntry {
                key: key.to_owned(),
                entry_type,
                line,
            },
            fields,
            range: head.start()..end,
        })
    })
}

pub fn collect_bib_entries(bib_text: &str, source_file: &str) -> Vec<Value> {
    let mut seen = HashSet::new();
    let mut entries = Vec::new();
    for record in bib_records(bib_text) {
        let BibEntry {
            key,
            entry_type,
            line,
        } = record.entry;
        if !seen.insert(key.clone()) {
            continue;
        }
        let fields = record.fields.unwrap_or_default();
        let author_raw = fields.get("author").copied().unwrap_or("");
        let authors: Vec<String> = re_and_split()
            .split(author_raw)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        let first_author = authors.first().cloned().unwrap_or_default();
        entries.push(json!({
            "key": key,
            "entry_type": entry_type,
            "line": line,
            "source_file": source_file,
            "doi": fields.get("doi").copied().unwrap_or(""),
            "title": fields.get("title").copied().unwrap_or(""),
            "author": first_author,
            "authors": authors,
            "year": fields.get("year").copied().unwrap_or(""),
        }));
        if entries.len() >= MAX_BIB_ENTRIES {
            break;
        }
    }
    entries
}

pub fn round_n(val: f64, digits: i32) -> f64 {
    let factor = 10f64.powi(digits);
    (val * factor).round() / factor
}

// A DOI field needs a literal DOI. Unlike identifier_kind, do not turn a
// bare arXiv ID into a claim that the provider supplied a DOI.
fn citation_doi(value: &str) -> Option<&str> {
    let doi = strip_doi_wrapper(value);
    let prefix = re_doi_prefix().find(doi)?;
    (prefix.end() < doi.len()
        && prefix.as_str().is_ascii()
        && !doi.chars().any(|c| c.is_whitespace() || c.is_control()))
    .then_some(doi)
}

fn first_author_matches(entry: &Value, authors: &[Value]) -> bool {
    let claimed = entry
        .get("author")
        .filter(|v| !v.is_null() && *v != "")
        .or_else(|| entry.get("authors")?.get(0));
    let Some(claimed) = claimed else {
        return true;
    };
    let (Some(claimed), Some(first)) = (claimed.as_str(), authors.first().and_then(Value::as_str))
    else {
        return false;
    };
    let expected = surname(claimed);
    if expected.is_empty() {
        // Two names that both disappear under ASCII folding are not evidence
        // of a match. An identical full name can still be compared directly.
        return claimed.trim() == first.trim() && claimed.chars().any(char::is_alphabetic);
    }
    expected == surname(first)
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
                "claimed_doi": entry_doi,
                "doi": "",
                "openalex_id": "",
                "similarity": sim_rounded,
            }
        });
    };
    // The paper audit passes normalize_work output, while index searches
    // pass raw works. Normalizing twice loses the OpenAlex ID and metadata.
    let owned;
    let normalized = if w.get("openalex_id").is_some() && w.get("display_name").is_none() {
        w
    } else {
        owned = normalize_work(w);
        &owned
    };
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

    let status = if is_retracted {
        "retracted"
    } else {
        let entry_title = value_as_string(entry.get("title"));
        let returned_doi = w.get("doi").and_then(Value::as_str).and_then(citation_doi);
        let pid_ok = if entry_doi.trim().is_empty() {
            let openalex_id = normalized.get("openalex_id").and_then(Value::as_str);
            !entry_title.trim().is_empty()
                && (returned_doi.is_some()
                    || openalex_id.is_some_and(|id| re_openalex_id().is_match(id)))
        } else {
            citation_doi(&entry_doi)
                .zip(returned_doi)
                .is_some_and(|(claimed, returned)| claimed.eq_ignore_ascii_case(returned))
        };
        let title_ok = entry_title.is_empty() || similarity >= SIMILARITY_THRESHOLD;

        let entry_year_str = value_as_string(entry.get("year"));
        let year_ok = if entry_year_str.is_empty() {
            true
        } else {
            let ey: String = entry_year_str.chars().take(4).collect();
            let norm_year_str = value_as_string(Some(&norm_year));
            match (ey.parse::<u64>(), norm_year_str.parse::<u64>()) {
                (Ok(a), Ok(b)) => a.abs_diff(b) <= YEAR_TOLERANCE,
                _ => false,
            }
        };

        if pid_ok && title_ok && year_ok && first_author_matches(entry, &norm_authors) {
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
            "claimed_doi": entry_doi,
            "doi": norm_doi,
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
            let field = |key: &str| author.get(key).and_then(Value::as_str).unwrap_or("").trim();
            let family = field("family");
            let full = if family.is_empty() {
                // A group name is usable, a given name alone supplies no surname.
                field("name").to_owned()
            } else {
                format!("{} {family}", field("given"))
                    .trim_start()
                    .to_owned()
            };
            authorships.push(json!({"author": {"display_name": full}}));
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
    plan_bib_entries(existing_text, entries, max_entries, max_bytes, false)
}

/// An anchored insertion must leave the exact requested key defined.
pub fn plan_cite_entry(existing_text: &str, entry: &(String, String)) -> PaperResult<Value> {
    plan_bib_entries(
        existing_text,
        std::slice::from_ref(entry),
        MAX_BIB_ENTRIES,
        MAX_BIB_BYTES,
        true,
    )
}

fn plan_bib_entries(
    existing_text: &str,
    entries: &[(String, String)],
    max_entries: usize,
    max_bytes: usize,
    require_cite_key: bool,
) -> PaperResult<Value> {
    use std::collections::hash_map::Entry;

    let fold_doi = |doi: &str| citation_doi(doi).unwrap_or(doi).to_ascii_lowercase();
    // A skipped key can still be inserted into TeX. Keep its own DOI evidence,
    // withholding it for incomplete records and multiply defined keys.
    let mut key_dois = HashMap::new();
    let mut existing_dois = HashSet::new();
    for record in bib_records(existing_text) {
        let doi = record.fields.and_then(|fields| fields.get("doi").copied());
        if let Some(doi) = doi {
            existing_dois.insert(fold_doi(doi));
        }
        let slot = match key_dois.entry(record.entry.key) {
            Entry::Vacant(slot) => slot,
            Entry::Occupied(mut slot) => {
                slot.insert(None);
                continue;
            }
        };
        slot.insert(doi);
        if key_dois.len() > max_entries {
            return Err(PaperError::build_error(
                "bib_limit",
                format!("Bibliography exceeds the {max_entries}-entry .bib cap"),
            ));
        }
    }

    let mut added: Vec<String> = Vec::new();
    let mut skipped: Vec<String> = Vec::new();
    let mut blocks: Vec<String> = Vec::new();

    for (bibtex, key) in entries {
        validate_key(key)?;
        let block = bibtex.trim();
        let fields = bib_records(block)
            .next()
            .filter(|record| record.range == (0..block.len()) && record.entry.key == *key)
            .and_then(|record| record.fields)
            .ok_or_else(|| {
                PaperError::build_error(
                    "bibtex_invalid",
                    format!(
                        "Expected one complete BibTeX record with key {key} and no conflicting DOI"
                    ),
                )
            })?;
        let doi = fields.get("doi").copied();
        let existing = key_dois.get(key);
        if let (Some(claim), Some(prior)) = (doi, existing) {
            if !citation_doi(claim)
                .zip(prior.and_then(citation_doi))
                .is_some_and(|(requested, stored)| requested.eq_ignore_ascii_case(stored))
            {
                return Err(PaperError::build_error(
                    "bibtex_invalid",
                    format!(
                        "Cannot confirm the requested DOI for existing BibTeX key {key}. \
                         Check the record or choose a different key."
                    ),
                ));
            }
        }
        let folded_doi = doi.map(fold_doi).unwrap_or_default();
        let duplicate_doi = !folded_doi.is_empty() && existing_dois.contains(&folded_doi);
        if require_cite_key && existing.is_none() && duplicate_doi {
            return Err(PaperError::build_error(
                "bibtex_invalid",
                format!("This DOI already has another BibTeX key. Use the existing key instead of {key}."),
            ));
        }
        if existing.is_some() || duplicate_doi {
            skipped.push(key.clone());
            continue;
        }
        if key_dois.len() >= max_entries {
            return Err(PaperError::build_error(
                "bib_limit",
                format!("Appending would exceed the {max_entries}-entry .bib cap"),
            ));
        }
        blocks.push(block.to_owned());
        key_dois.insert(key.clone(), doi);
        if !folded_doi.is_empty() {
            existing_dois.insert(folded_doi);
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

fn already_cited_near(text: &str, start: usize, end: usize, key: &str) -> bool {
    if !re_cite_command().is_match(&text[start..end]) {
        return false;
    }
    // A comment or escaped command can start before the search window.
    // Map both original boundaries before looking for visible citations.
    let line_start = text[..start].rfind('\n').map_or(0, |i| i + 1);
    let source = &text[line_start..];
    let cleaned;
    let (source, window) = if source.contains('%') {
        let start = strip_tex_comments(&text[line_start..start]).len();
        let end = strip_tex_comments(&text[line_start..end]).len();
        cleaned = strip_tex_comments(source);
        (cleaned.as_str(), start..end)
    } else {
        (source, start - line_start..end - line_start)
    };
    let mut groups = citation_groups(source, window);
    groups.any(|(command, group)| {
        command.as_str() != r"\nocite" && group.split(',').any(|entry| entry.trim() == key)
    })
}

pub fn plan_insert_cite(
    tex_text: &str,
    rel_path: &str,
    anchor: &str,
    key: &str,
    position: &str,
) -> PaperResult<Value> {
    let key = validate_key(key)?;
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
    let mut matches = tex_text.match_indices(anchor);
    let Some((at, _)) = matches.next() else {
        return Err(PaperError::build_error(
            "anchor_not_found",
            format!("Anchor text does not appear in {rel}"),
        ));
    };
    let occurrences = 1 + matches.count();
    if occurrences > 1 {
        return Err(PaperError::build_error(
            "anchor_ambiguous",
            format!(
                "Anchor text appears {occurrences} times in {rel}; pass a longer, unique anchor"
            ),
        ));
    }
    let after = !position.eq_ignore_ascii_case("before");
    let insertion = if after { at + anchor.len() } else { at };
    let line_prefix = tex_text[..insertion]
        .rsplit('\n')
        .next()
        .unwrap_or_default();
    if line_prefix.contains('%') && strip_tex_comments(line_prefix).len() != line_prefix.len() {
        return Err(PaperError::build_error(
            "anchor_not_found",
            format!("Citation would fall inside a TeX comment in {rel}. Choose an anchor in the manuscript text."),
        ));
    }
    let (start, end) = if after {
        (at, slice_chars_end(tex_text, insertion, 160))
    } else {
        // Walk back up to 160 chars before `at`
        let start = tex_text[..at]
            .char_indices()
            .rev()
            .nth(159)
            .map(|(i, _)| i)
            .unwrap_or(0);
        (start, at + anchor.len())
    };
    if already_cited_near(tex_text, start, end, &key) {
        return Ok(json!({
            "already_cited": true,
            "path": rel,
            "key": key,
            "replace": "",
        }));
    }
    let citation = format!("\\cite{{{key}}}");
    let replace = if after {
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

struct DuplicateBibKey<'a> {
    key: String,
    other_file: Option<(&'a str, usize)>,
}

/// Keep the first definition across all files, even when a later file
/// repeats the key locally. Frozen builds can drop each .bib after indexing.
#[derive(Default)]
pub(crate) struct AuditBibliography<'a> {
    has_files: bool,
    first: HashMap<String, (&'a str, usize)>,
    duplicates: Vec<DuplicateBibKey<'a>>,
}

impl<'a> AuditBibliography<'a> {
    pub(crate) fn add_file(&mut self, path: &'a str, text: &str) {
        use std::collections::hash_map::Entry;

        const MAX_DUPLICATE_WARNINGS: usize = 8;
        self.has_files = true;
        let mut report = |key: &str, other_file| {
            if let Some(dup) = self.duplicates.iter_mut().find(|dup| dup.key == key) {
                dup.other_file = dup.other_file.or(other_file);
            } else if self.duplicates.len() < MAX_DUPLICATE_WARNINGS {
                self.duplicates.push(DuplicateBibKey {
                    key: key.to_owned(),
                    other_file,
                });
            }
        };
        let (entries, repeated) = parse_bib_entries(text, MAX_BIB_ENTRIES);
        for entry in entries {
            match self.first.entry(entry.key) {
                Entry::Vacant(slot) => {
                    slot.insert((path, entry.line));
                }
                Entry::Occupied(slot) => report(slot.key(), Some((path, entry.line))),
            }
        }
        for key in repeated {
            report(&key, None);
        }
    }
}

/// Source-level citation/reference audit.
pub fn audit_citations_from_texts(
    tex_files: &[(String, String)],
    bib_files: &[(String, String)],
    existing: &[Value],
) -> Vec<Value> {
    let mut bibliography = AuditBibliography::default();
    for (path, text) in bib_files {
        bibliography.add_file(path, text);
    }
    audit_citations_with_bibliography(tex_files, &bibliography, existing)
}

pub(crate) fn audit_citations_with_bibliography(
    tex_files: &[(String, String)],
    bibliography: &AuditBibliography<'_>,
    existing: &[Value],
) -> Vec<Value> {
    if tex_files.is_empty() && !bibliography.has_files {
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

    for (path, raw) in tex_files {
        let text = strip_tex_comments(raw);
        for (key, line) in citation_keys(&text) {
            cites
                .entry(key.to_owned())
                .or_insert_with(|| (path.clone(), line));
        }
        let (mut scanned, mut line) = (0, 1);
        for (offset, key) in crate::tex_diagnostics::reference_targets(&text) {
            line += text[scanned..offset]
                .bytes()
                .filter(|&b| b == b'\n')
                .count();
            scanned = offset;
            if key.chars().count() <= 256 && !re_macro_param().is_match(key) {
                refs.entry(key.to_owned())
                    .or_insert_with(|| (path.clone(), line));
            }
        }
        for cap in re_label().captures_iter(&text) {
            labels.insert(cap[1].to_owned());
        }
    }

    if cites.is_empty() && refs.is_empty() && !bibliography.has_files {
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
    if bibliography.has_files {
        let bib_keys = &bibliography.first;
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
        for DuplicateBibKey { key, other_file } in &bibliography.duplicates {
            let (path, line) = bib_keys[key];
            let mut message = format!("BibTeX key '{key}' is defined more than once");
            if let Some((other_path, other_line)) = other_file {
                message.push_str(&format!(" (also in {other_path}:{other_line})"));
            }
            rows.push(make_row(
                "warning",
                "duplicate_bib_key",
                message,
                path,
                Some(line),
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
    RE.get_or_init(|| Regex::new(r"^(\d{4}\.\d{4,5})(v\d+)?$").expect("static regex"))
}

fn re_arxiv_legacy() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^([a-z-]+/\d{7})(v\d+)?$").expect("static regex"))
}

fn re_arxiv_prefixed() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^arxiv\s*:\s*([a-z-]+/\d{7}|\d{4}\.\d{4,5})(v\d+)?$")
            .expect("static regex")
    })
}

fn re_arxiv_url_modern() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"arxiv\.org/(?:abs|pdf)/(\d{4}\.\d{4,5}(?:v\d+)?)").expect("static regex")
    })
}

fn re_arxiv_url_legacy() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"arxiv\.org/(?:abs|pdf)/([a-z-]+/\d{7}(?:v\d+)?)").expect("static regex")
    })
}

fn re_trailing_version() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)v\d+$").expect("static regex"))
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
            .expect("static regex")
    })
}

fn re_meta_content_first() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"(?i)<meta[^>]+content=["']([^"']+)["'][^>]+name=["']citation_title["']"#)
            .expect("static regex")
    })
}

fn re_html_title() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?is)<title>(.*?)</title>").expect("static regex"))
}

fn re_bracket_prefix() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\s*\[[^\]]+\]\s*").expect("static regex"))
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

// ── Direct PDF URL helpers (`packages/tofu-paper/src`) ────────────────────────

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
    RE.get_or_init(|| Regex::new(r"[^A-Za-z0-9._-]+").expect("static regex"))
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
    static RE_SEP: OnceLock<Regex> = OnceLock::new();
    let base = sanitized_url_basename(url_str);
    let stem = if base.to_ascii_lowercase().ends_with(".pdf") {
        &base[..base.len() - 4]
    } else {
        &base
    };
    let re_sep = RE_SEP.get_or_init(|| Regex::new(r"[_-]+").expect("static regex"));
    let cleaned = re_sep.replace_all(stem, " ").trim().to_owned();
    if cleaned.is_empty() {
        base
    } else {
        cleaned
    }
}

// ── Deep Pass 2: Citation Verification, Atom XML, Walking, Audit Pages ───

const CITATION_SIMILARITY_THRESHOLD: f64 = 0.85;
const CITATION_YEAR_TOLERANCE: i64 = 1;
const CITATION_MAX_AUTHORS: usize = 8;
const CITATION_VERIFY_MAX_ENTRIES: usize = 8;
const CITATION_MAX_SOURCE_FILES: usize = 512;
const CITATION_MAX_SOURCE_BYTES: usize = 8 * 1024 * 1024;
const CITATION_MAX_WALK_DEPTH: usize = 5;
const CITATION_MAX_TEX_BYTES: usize = 2 * 1024 * 1024;
const PAPER_TITLE_BATCH_MAX_IDS: usize = 20;
const ARXIV_API_URL: &str = "http://export.arxiv.org/api/query";

fn xml_unescape(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'&' {
            if let Some(rel_semi) = s[i..].find(';') {
                let entity = &s[i + 1..i + rel_semi];
                let decoded: Option<char> = match entity {
                    "amp" => Some('&'),
                    "lt" => Some('<'),
                    "gt" => Some('>'),
                    "quot" => Some('"'),
                    "apos" => Some('\''),
                    e if e.starts_with("#x") || e.starts_with("#X") => {
                        u32::from_str_radix(&e[2..], 16)
                            .ok()
                            .and_then(char::from_u32)
                    }
                    e if e.starts_with('#') => e[1..].parse::<u32>().ok().and_then(char::from_u32),
                    _ => None,
                };
                if let Some(ch) = decoded {
                    out.push(ch);
                    i += rel_semi + 1;
                    continue;
                }
            }
        }
        let ch = s[i..].chars().next().expect("valid utf8");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn atom_feed_root_tag(xml: &str) -> Result<String, &'static str> {
    let mut rest = xml.trim_start_matches('\u{feff}').trim_start();
    loop {
        if let Some(after_pi) = rest.strip_prefix("<?") {
            let Some(end) = after_pi.find("?>") else {
                return Err("malformed XML");
            };
            rest = after_pi[end + 2..].trim_start();
        } else if let Some(after_c) = rest.strip_prefix("<!--") {
            let Some(end) = after_c.find("-->") else {
                return Err("malformed XML");
            };
            rest = after_c[end + 3..].trim_start();
        } else if let Some(after_dt) = rest.strip_prefix("<!") {
            let Some(end) = after_dt.find('>') else {
                return Err("malformed XML");
            };
            rest = after_dt[end + 1..].trim_start();
        } else {
            break;
        }
    }
    let Some(after_lt) = rest.strip_prefix('<') else {
        return Err("malformed XML");
    };
    let end = after_lt
        .find(|c: char| c.is_whitespace() || c == '>' || c == '/')
        .ok_or("malformed XML")?;
    let tag = &after_lt[..end];
    if tag.is_empty() || !after_lt.contains('>') {
        return Err("malformed XML");
    }
    // Minimal well-formedness check: root closing tag exists unless self-closing.
    let close_bracket = after_lt.find('>').ok_or("malformed XML")?;
    let self_closing = close_bracket > 0 && after_lt.as_bytes()[close_bracket - 1] == b'/';
    if !self_closing && !rest.contains(&format!("</{tag}>")) {
        return Err("malformed XML");
    }
    Ok(tag.to_string())
}

fn extract_xml_blocks<'a>(xml: &'a str, tag: &str) -> Vec<&'a str> {
    let mut blocks = Vec::new();
    let open_prefix = format!("<{tag}");
    let close_tag = format!("</{tag}>");
    let mut pos = 0usize;
    while let Some(start_rel) = xml[pos..].find(&open_prefix) {
        let start = pos + start_rel;
        let after_name = start + open_prefix.len();
        let next_b = xml.as_bytes().get(after_name).copied();
        if !matches!(next_b, Some(b'>' | b' ' | b'\t' | b'\r' | b'\n' | b'/')) {
            pos = after_name;
            continue;
        }
        let Some(open_end_rel) = xml[after_name..].find('>') else {
            break;
        };
        let content_start = after_name + open_end_rel + 1;
        if open_end_rel > 0 && xml.as_bytes()[after_name + open_end_rel - 1] == b'/' {
            pos = content_start;
            continue;
        }
        let Some(close_rel) = xml[content_start..].find(&close_tag) else {
            break;
        };
        blocks.push(&xml[content_start..content_start + close_rel]);
        pos = content_start + close_rel + close_tag.len();
    }
    blocks
}

fn first_xml_tag_text(block: &str, tag: &str) -> String {
    extract_xml_blocks(block, tag)
        .into_iter()
        .next()
        .map(xml_unescape)
        .unwrap_or_default()
}

fn arxiv_atom_doi(id: &str) -> String {
    // The entire Atom ID must identify a work. A substring match could
    // turn a malformed URL into evidence for a different paper.
    let id = id.trim();
    if !id.is_ascii() {
        return String::new();
    }
    let aid = id
        .strip_prefix("https://arxiv.org/abs/")
        .or_else(|| id.strip_prefix("http://arxiv.org/abs/"))
        .unwrap_or(id);
    re_arxiv_modern()
        .captures(aid)
        .or_else(|| re_arxiv_legacy().captures(aid))
        .map(|cap| format!("https://doi.org/10.48550/arXiv.{}", &cap[1]))
        .unwrap_or_default()
}

fn audit_cursor_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^c1:([0-9a-f]{64}):(0|[1-9][0-9]{0,9})$").expect("valid cursor regex")
    })
}

/// Op: `parse_arxiv_verify_atom`
pub fn parse_arxiv_verify_atom(payload: &Value) -> PaperResult<Value> {
    let xml = payload.get("xml").and_then(Value::as_str).unwrap_or("");
    let entry = payload.get("entry").unwrap_or(&Value::Null);
    if xml.trim().is_empty() {
        return Err(PaperError::build_error(
            "citation_backend",
            "arXiv returned empty payload",
        ));
    }
    let root_tag = atom_feed_root_tag(xml)
        .map_err(|_| PaperError::build_error("citation_backend", "arXiv returned malformed XML"))?;
    if !root_tag.ends_with("feed") {
        return Err(PaperError::build_error(
            "citation_backend",
            "arXiv returned non-feed XML",
        ));
    }

    let title = entry
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let entry_year_str: String = entry
        .get("year")
        .map(|v| match v {
            Value::String(s) => s.clone(),
            Value::Number(n) => n.to_string(),
            _ => String::new(),
        })
        .unwrap_or_default()
        .chars()
        .take(4)
        .collect();
    let entry_year_num = entry_year_str.parse::<i64>().ok();

    let mut best: Option<Value> = None;
    let mut best_sim: f64 = 0.0;

    for node in extract_xml_blocks(xml, "entry").into_iter().take(5) {
        let t = strip_arxiv_text(&first_xml_tag_text(node, "title"));
        let sim = title_similarity(title, &t);
        if sim > best_sim {
            let pub_str: String = first_xml_tag_text(node, "published")
                .chars()
                .take(4)
                .collect();
            let upd_str: String = first_xml_tag_text(node, "updated")
                .chars()
                .take(4)
                .collect();
            let pub_num = pub_str.parse::<i64>().ok();
            let upd_num = upd_str.parse::<i64>().ok();

            let mut year_val: Value = match pub_num {
                Some(y) => json!(y),
                None => Value::String(String::new()),
            };
            if let (Some(ey), Some(py), Some(uy)) = (entry_year_num, pub_num, upd_num) {
                if (ey - py).abs() > CITATION_YEAR_TOLERANCE
                    && (ey - uy).abs() <= CITATION_YEAR_TOLERANCE
                {
                    year_val = json!(uy);
                }
            }

            let authors: Vec<Value> = extract_xml_blocks(node, "author")
                .into_iter()
                .take(CITATION_MAX_AUTHORS)
                .map(|a| {
                    let name = strip_arxiv_text(&first_xml_tag_text(a, "name"));
                    json!({"author": {"display_name": name}})
                })
                .collect();

            best = Some(json!({
                "id": "",
                "doi": arxiv_atom_doi(&first_xml_tag_text(node, "id")),
                "display_name": t,
                "authorships": authors,
                "publication_year": year_val,
                "primary_location": {"source": {"display_name": "arXiv"}},
                "is_retracted": false,
            }));
            best_sim = sim;
        }
    }

    match best {
        Some(work) if best_sim >= CITATION_SIMILARITY_THRESHOLD => {
            Ok(classify_citation(entry, Some(&work), best_sim))
        }
        _ => Ok(Value::Null),
    }
}

/// Op: `select_and_classify_crossref_items`
pub fn select_and_classify_crossref_items(payload: &Value) -> PaperResult<Value> {
    let entry = payload.get("entry").unwrap_or(&Value::Null);
    let data = payload.get("data").unwrap_or(&Value::Null);
    let by_doi = payload
        .get("by_doi")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let title = entry
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();

    if by_doi {
        let Some(item) = data.get("message").filter(|v| v.is_object()) else {
            return Err(PaperError::build_error(
                "citation_backend",
                "Crossref returned malformed work payload",
            ));
        };
        let work = crossref_item_to_work(item);
        let sim = if !title.is_empty() {
            title_similarity(
                title,
                work.get("display_name")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
            )
        } else {
            1.0
        };
        return Ok(classify_citation(entry, Some(&work), sim));
    }

    let Some(items) = data
        .get("message")
        .and_then(Value::as_object)
        .and_then(|m| m.get("items"))
        .and_then(Value::as_array)
    else {
        return Err(PaperError::build_error(
            "citation_backend",
            "Crossref returned malformed search payload",
        ));
    };

    let mut best: Option<Value> = None;
    let mut best_sim: f64 = 0.0;
    for item in items.iter().take(5) {
        if !item.is_object() {
            continue;
        }
        let work = crossref_item_to_work(item);
        let sim = title_similarity(
            title,
            work.get("display_name")
                .and_then(Value::as_str)
                .unwrap_or(""),
        );
        if sim > best_sim {
            best = Some(work);
            best_sim = sim;
        }
    }
    match best {
        Some(work) if best_sim >= CITATION_SIMILARITY_THRESHOLD => {
            Ok(classify_citation(entry, Some(&work), best_sim))
        }
        _ => Ok(Value::Null),
    }
}

/// Op: `select_and_classify_openalex_results`
pub fn select_and_classify_openalex_results(payload: &Value) -> PaperResult<Value> {
    let entry = payload.get("entry").unwrap_or(&Value::Null);
    let data = payload.get("data").unwrap_or(&Value::Null);
    let title = entry
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();

    let results = data
        .get("results")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let mut best: Option<&Value> = None;
    let mut best_sim: f64 = 0.0;
    for raw in results.iter().take(5) {
        if !raw.is_object() {
            continue;
        }
        let sim = title_similarity(
            title,
            raw.get("display_name")
                .and_then(Value::as_str)
                .unwrap_or(""),
        );
        if sim > best_sim {
            best = Some(raw);
            best_sim = sim;
        }
    }
    match best {
        Some(work) if best_sim >= CITATION_SIMILARITY_THRESHOLD => {
            Ok(classify_citation(entry, Some(work), best_sim))
        }
        _ => Ok(classify_citation(entry, None, best_sim)),
    }
}

fn citation_safe_join_fs(base: &str, rel_path: &str) -> PaperResult<(String, std::path::PathBuf)> {
    let short_raw: String = rel_path.chars().take(160).collect();
    if rel_path.contains('\0') {
        return Err(PaperError::build_error(
            "source_path",
            format!("Path '{short_raw}' escapes the document root"),
        ));
    }
    let normalized = rel_path.replace('\\', "/");
    let trimmed = normalized.trim_start_matches('/');
    let mut segments: Vec<&str> = Vec::new();
    for seg in trimmed.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." || seg.contains(':') {
            return Err(PaperError::build_error(
                "source_path",
                format!("Path '{short_raw}' escapes the document root"),
            ));
        }
        segments.push(seg);
    }
    if segments.is_empty() {
        return Err(PaperError::build_error(
            "source_path",
            format!("Path '{short_raw}' escapes the document root"),
        ));
    }
    let rel = segments.join("/");
    let root = std::fs::canonicalize(base).map_err(|_| {
        PaperError::build_error(
            "source_path",
            format!("Path '{short_raw}' escapes the document root"),
        )
    })?;
    // Inspect every ancestor and target component via lstat so new files can
    // never be resolved or created outside `root` through a symlinked parent
    // or dangling symlink target.
    let mut cursor = root.clone();
    for seg in &segments {
        cursor.push(seg);
        match std::fs::symlink_metadata(&cursor) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(PaperError::build_error(
                        "source_path",
                        format!("Path '{short_raw}' escapes the document root"),
                    ));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => {
                return Err(PaperError::build_error(
                    "source_path",
                    format!("Path '{short_raw}' escapes the document root"),
                ));
            }
        }
    }
    let target = match std::fs::canonicalize(&cursor) {
        Ok(canon) => {
            if canon != root && !canon.starts_with(&root) {
                return Err(PaperError::build_error(
                    "source_path",
                    format!("Path '{short_raw}' escapes the document root"),
                ));
            }
            canon
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => cursor,
        Err(_) => {
            return Err(PaperError::build_error(
                "source_path",
                format!("Path '{short_raw}' escapes the document root"),
            ));
        }
    };
    Ok((rel, target))
}

/// Op: `citation_safe_rel_path`
pub fn citation_safe_rel_path(payload: &Value) -> PaperResult<Value> {
    let base = payload.get("base").and_then(Value::as_str).unwrap_or("");
    let rel_path = payload
        .get("rel_path")
        .and_then(Value::as_str)
        .unwrap_or("");
    let (rel, target) = citation_safe_join_fs(base, rel_path)?;
    Ok(json!({
        "rel": rel,
        "target": target.to_string_lossy(),
    }))
}

fn citation_walk_sources_fs(
    base: &str,
    suffixes: &[String],
    require_complete: bool,
) -> PaperResult<Vec<String>> {
    let root = std::fs::canonicalize(base).map_err(|e| {
        PaperError::build_error("source_path", format!("Cannot walk document root: {e}"))
    })?;
    let mut found: Vec<String> = Vec::new();
    let lower_suffixes: Vec<String> = suffixes.iter().map(|s| s.to_ascii_lowercase()).collect();

    fn walk(
        current: &std::path::Path,
        rel_dir: &str,
        depth: usize,
        lower_suffixes: &[String],
        require_complete: bool,
        found: &mut Vec<String>,
    ) -> PaperResult<bool> {
        let rd = match std::fs::read_dir(current) {
            Ok(it) => it,
            Err(e) => {
                if require_complete {
                    return Err(PaperError::build_error(
                        "source_path",
                        format!("Cannot walk document root: {e}"),
                    ));
                }
                return Ok(true);
            }
        };
        let mut dirs: Vec<String> = Vec::new();
        let mut files: Vec<String> = Vec::new();
        for entry in rd {
            let entry = match entry {
                Ok(e) => e,
                Err(e) => {
                    if require_complete {
                        return Err(PaperError::build_error(
                            "source_path",
                            format!("Cannot walk document root: {e}"),
                        ));
                    }
                    continue;
                }
            };
            let name = entry.file_name().to_string_lossy().into_owned();
            let p = entry.path();
            let meta = match std::fs::symlink_metadata(&p) {
                Ok(m) => m,
                Err(e) => {
                    if require_complete {
                        return Err(PaperError::build_error(
                            "source_path",
                            format!("Cannot walk document root: {e}"),
                        ));
                    }
                    continue;
                }
            };
            let ft = meta.file_type();
            if ft.is_symlink() {
                // `lstat.is_dir()` is always false for symlinks; check `is_symlink()`
                // BEFORE `is_dir()` so symlinked directories are never misclassified
                // as files or silently bypassed under `require_complete`.
                let skip_dir = name.starts_with('.')
                    || matches!(
                        name.as_str(),
                        "node_modules" | "__pycache__" | "venv" | ".venv"
                    );
                if require_complete {
                    let target_is_dir = std::fs::metadata(&p).map(|m| m.is_dir()).unwrap_or(false);
                    if target_is_dir && !skip_dir {
                        return Err(PaperError::build_error(
                            "source_path",
                            "Citation source walk cannot certify symlinked directories",
                        ));
                    }
                    let lower = name.to_ascii_lowercase();
                    if lower_suffixes.iter().any(|suf| lower.ends_with(suf)) {
                        return Err(PaperError::build_error(
                            "source_path",
                            "Citation source walk cannot certify symlinked source files",
                        ));
                    }
                }
                continue;
            }
            if ft.is_dir() {
                if !name.starts_with('.')
                    && !matches!(
                        name.as_str(),
                        "node_modules" | "__pycache__" | "venv" | ".venv"
                    )
                {
                    dirs.push(name);
                }
            } else if ft.is_file() {
                files.push(name);
            } else if require_complete {
                let lower = name.to_ascii_lowercase();
                if lower_suffixes.iter().any(|suf| lower.ends_with(suf)) {
                    return Err(PaperError::build_error(
                        "source_path",
                        "Citation source walk cannot certify non-regular source files",
                    ));
                }
            }
        }
        dirs.sort();
        files.sort();

        if require_complete && !dirs.is_empty() && depth >= CITATION_MAX_WALK_DEPTH {
            return Err(PaperError::build_error(
                "source_limit",
                "Citation source walk exceeds the depth budget",
            ));
        }

        for name in files {
            let lower = name.to_ascii_lowercase();
            if lower_suffixes.iter().any(|suf| lower.ends_with(suf)) {
                let rel = if rel_dir.is_empty() {
                    name
                } else {
                    format!("{rel_dir}/{name}")
                };
                found.push(rel);
                if require_complete && found.len() > CITATION_MAX_SOURCE_FILES {
                    return Err(PaperError::build_error(
                        "source_limit",
                        "Citation source walk exceeds the file budget",
                    ));
                }
                if !require_complete && found.len() >= CITATION_MAX_SOURCE_FILES {
                    return Ok(false);
                }
            }
        }

        if depth < CITATION_MAX_WALK_DEPTH {
            for d in dirs {
                let child_rel = if rel_dir.is_empty() {
                    d.clone()
                } else {
                    format!("{rel_dir}/{d}")
                };
                let cont = walk(
                    &current.join(&d),
                    &child_rel,
                    depth + 1,
                    lower_suffixes,
                    require_complete,
                    found,
                )?;
                if !cont {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    walk(&root, "", 0, &lower_suffixes, require_complete, &mut found)?;
    Ok(found)
}

/// Op: `citation_walk_sources`
pub fn citation_walk_sources(payload: &Value) -> PaperResult<Value> {
    let base = payload.get("base").and_then(Value::as_str).unwrap_or("");
    let suffixes: Vec<String> = payload
        .get("suffixes")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let require_complete = payload
        .get("require_complete")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let found = citation_walk_sources_fs(base, &suffixes, require_complete)?;
    Ok(json!(found))
}

/// Op: `citation_default_bib_path`
pub fn citation_default_bib_path(payload: &Value) -> PaperResult<Value> {
    let base = payload.get("base").and_then(Value::as_str).unwrap_or("");
    let main_file = payload
        .get("main_file")
        .and_then(Value::as_str)
        .unwrap_or("");
    let bibs = citation_walk_sources_fs(base, &[".bib".to_string()], false)?;
    let main_dir = if let Some((dir, _)) = main_file.rsplit_once('/') {
        format!("{dir}/")
    } else {
        String::new()
    };
    if !main_dir.is_empty() {
        for rel in &bibs {
            if rel.starts_with(&main_dir) {
                return Ok(Value::String(rel.clone()));
            }
        }
    }
    if let Some(first) = bibs.first() {
        return Ok(Value::String(first.clone()));
    }
    Ok(Value::String(format!("{main_dir}refs.bib")))
}

/// Op: `format_skipped_verify_row`
pub fn format_skipped_verify_row(payload: &Value) -> PaperResult<Value> {
    let key = payload.get("key").and_then(Value::as_str).unwrap_or("");
    let reason = payload.get("reason").and_then(Value::as_str).unwrap_or("");
    match reason {
        "local_audit_only" => Ok(json!({
            "key": key,
            "status": "skipped",
            "evidence": {},
            "reason": reason,
            "note": "pass verify_remote=true for a live OpenAlex check",
        })),
        "no_doi_or_title" => Ok(json!({
            "key": key,
            "status": "skipped",
            "evidence": {
                "matched_title": "",
                "matched_year": "",
                "matched_venue": "",
                "doi": "",
                "openalex_id": "",
                "similarity": 0.0,
            },
            "note": "entry has neither DOI nor title",
        })),
        "entry_limit" => {
            let max_entries = payload
                .get("max_entries")
                .and_then(Value::as_u64)
                .unwrap_or(CITATION_VERIFY_MAX_ENTRIES as u64);
            Ok(json!({
                "key": key,
                "status": "skipped",
                "evidence": {},
                "reason": "entry_limit",
                "note": format!("beyond the {max_entries}-entry verification budget"),
            }))
        }
        "deadline" => Ok(json!({
            "key": key,
            "status": "skipped",
            "evidence": {},
            "reason": "deadline",
            "note": "verification time budget exhausted",
        })),
        _ => {
            let exc_name = payload
                .get("exc_name")
                .and_then(Value::as_str)
                .unwrap_or("Exception");
            Ok(json!({
                "key": key,
                "status": "skipped",
                "evidence": {},
                "reason": "backend_unavailable",
                "note": format!("backend unavailable: {exc_name}"),
            }))
        }
    }
}

fn snapshot_citation_sources_fs(
    base: &str,
    main_file: &str,
) -> PaperResult<(Vec<(String, String)>, String)> {
    let mut paths = citation_walk_sources_fs(
        base,
        &[".bib".to_string(), ".tex".to_string(), ".ltx".to_string()],
        true,
    )?;
    paths.sort();

    let mut sources: Vec<(String, String)> = Vec::with_capacity(paths.len());
    let mut identities: Vec<Value> = Vec::with_capacity(paths.len());
    let mut total_size: usize = 0;

    for path in paths {
        let cap = if path.to_ascii_lowercase().ends_with(".bib") {
            MAX_BIB_BYTES
        } else {
            CITATION_MAX_TEX_BYTES
        };
        let (_, target) = citation_safe_join_fs(base, &path)?;
        let data = crate::build_runner::read_regular_nofollow_bounded(&target, cap as u64)
            .map_err(|err| {
                if err.kind() == std::io::ErrorKind::InvalidData {
                    PaperError::build_error(
                        "source_limit",
                        format!("{path} exceeds the {cap}-byte read budget"),
                    )
                } else {
                    PaperError::build_error(
                        "source_path",
                        format!("Cannot read citation source {path}"),
                    )
                }
            })?;
        total_size += data.len();
        if total_size > CITATION_MAX_SOURCE_BYTES {
            return Err(PaperError::build_error(
                "source_limit",
                "Citation sources exceed the total byte budget",
            ));
        }
        let mut h = Sha256::new();
        h.update(&data);
        identities.push(json!([path, hex::encode(h.finalize())]));
        sources.push((path, String::from_utf8_lossy(&data).into_owned()));
    }

    let real_base = std::fs::canonicalize(base)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| base.to_string());
    let identity = json!([1, real_base, main_file, identities]);
    let encoded = serde_json::to_string(&identity).unwrap_or_default();
    let mut dh = Sha256::new();
    dh.update(encoded.as_bytes());
    let digest = hex::encode(dh.finalize());
    Ok((sources, digest))
}

/// Op: `plan_citation_audit_page`
pub fn plan_citation_audit_page(payload: &Value) -> PaperResult<Value> {
    let base = payload.get("base").and_then(Value::as_str).unwrap_or("");
    let main_file = payload
        .get("main_file")
        .and_then(Value::as_str)
        .unwrap_or("");

    let max_entries_val = payload
        .get("max_entries")
        .cloned()
        .unwrap_or_else(|| json!(CITATION_VERIFY_MAX_ENTRIES));
    let max_entries = match &max_entries_val {
        Value::Number(n) if !n.is_f64() => n
            .as_u64()
            .map(|u| u as usize)
            .filter(|&u| (1..=CITATION_VERIFY_MAX_ENTRIES).contains(&u)),
        _ => None,
    }
    .ok_or_else(|| {
        PaperError::build_error("citation_query", "Invalid citation verification page size")
    })?;

    let cursor_val = payload
        .get("cursor")
        .cloned()
        .unwrap_or_else(|| Value::String(String::new()));
    let Some(cursor) = cursor_val.as_str() else {
        return Err(PaperError::build_error(
            "citation_cursor",
            "Invalid citation continuation cursor",
        ));
    };
    if !cursor.is_empty() && (cursor.len() > 80 || !audit_cursor_re().is_match(cursor)) {
        return Err(PaperError::build_error(
            "citation_cursor",
            "Invalid citation continuation cursor",
        ));
    }

    let (sources, source_digest) = snapshot_citation_sources_fs(base, main_file)?;
    let mut start: usize = 0;
    if !cursor.is_empty() {
        let caps = audit_cursor_re().captures(cursor).ok_or_else(|| {
            PaperError::build_error("citation_cursor", "Invalid citation continuation cursor")
        })?;
        if caps.get(1).map(|m| m.as_str()) != Some(source_digest.as_str()) {
            return Err(PaperError::build_error(
                "citation_source_changed",
                "Citation sources changed; restart the audit without a cursor",
            ));
        }
        start = caps
            .get(2)
            .and_then(|m| m.as_str().parse::<usize>().ok())
            .unwrap_or(0);
    }

    let mut bib_files: Vec<String> = Vec::new();
    let mut tex_files: Vec<String> = Vec::new();
    let mut tex_pairs: Vec<(String, String)> = Vec::new();
    let mut entries: Vec<Value> = Vec::new();
    let mut duplicates: HashSet<String> = HashSet::new();
    let mut bib_keys: HashSet<String> = HashSet::new();

    for (path, text) in &sources {
        let lower = path.to_ascii_lowercase();
        if lower.ends_with(".bib") {
            bib_files.push(path.clone());
            let (heads, repeated) = parse_bib_entries(text, MAX_BIB_ENTRIES + 1);
            if heads.len() > MAX_BIB_ENTRIES {
                return Err(PaperError::build_error(
                    "bib_limit",
                    format!("Bibliography {path} exceeds the entry budget"),
                ));
            }
            for head in heads {
                if !bib_keys.insert(head.key.clone()) {
                    duplicates.insert(head.key);
                }
            }
            for dup in repeated {
                duplicates.insert(dup);
            }
            entries.extend(collect_bib_entries(text, path));
        } else if lower.ends_with(".tex") || lower.ends_with(".ltx") {
            tex_files.push(path.clone());
            tex_pairs.push((path.clone(), text.clone()));
        }
    }

    if start > 0 && start >= entries.len() {
        return Err(PaperError::build_error(
            "citation_cursor",
            "Citation cursor is past the bibliography",
        ));
    }

    let mut cites: HashSet<String> = HashSet::new();
    for (_, text) in &tex_pairs {
        let cleaned = strip_tex_comments(text);
        cites.extend(citation_keys(&cleaned).map(|(key, _)| key.to_owned()));
    }

    let end_slice = (start + max_entries).min(entries.len());
    let batch: Vec<Value> = entries[start..end_slice].to_vec();

    let mut dup_sorted: Vec<String> = duplicates.into_iter().collect();
    dup_sorted.sort();
    let mut undefined: Vec<String> = cites
        .iter()
        .filter(|k| k.as_str() != "*" && !bib_keys.contains(k.as_str()))
        .cloned()
        .collect();
    undefined.sort();
    let mut unused: Vec<String> = if cites.contains("*") {
        Vec::new()
    } else {
        bib_keys
            .iter()
            .filter(|k| !cites.contains(k.as_str()))
            .cloned()
            .collect()
    };
    unused.sort();

    let first_bib = bib_files.first().map(String::as_str).unwrap_or("");
    let bibliography = bibliography_status_from_sources(&tex_pairs, first_bib);

    Ok(json!({
        "source_digest": source_digest,
        "start": start,
        "bib_files": bib_files,
        "tex_files": tex_files,
        "entries_total": entries.len(),
        "batch": batch,
        "duplicates": dup_sorted,
        "undefined": undefined,
        "unused": unused,
        "bibliography": bibliography,
    }))
}

/// Op: `finalize_citation_audit_page`
pub fn finalize_citation_audit_page(payload: &Value) -> PaperResult<Value> {
    let plan = payload.get("plan").unwrap_or(&Value::Null);
    let rows_in = payload
        .get("rows")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let verify_snapshot = payload
        .get("verify_snapshot")
        .and_then(Value::as_bool)
        .unwrap_or(true);

    let source_digest = plan
        .get("source_digest")
        .and_then(Value::as_str)
        .unwrap_or("");
    if verify_snapshot {
        let base = payload.get("base").and_then(Value::as_str).unwrap_or("");
        let main_file = payload
            .get("main_file")
            .and_then(Value::as_str)
            .unwrap_or("");
        let (_, current_digest) = snapshot_citation_sources_fs(base, main_file)?;
        if current_digest != source_digest {
            return Err(PaperError::build_error(
                "citation_source_changed",
                "Citation sources changed during verification; restart the audit",
            ));
        }
    }

    let start = plan.get("start").and_then(Value::as_u64).unwrap_or(0) as usize;
    let entries_total = plan
        .get("entries_total")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let batch = plan
        .get("batch")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let attempted = rows_in
        .iter()
        .position(|r| {
            matches!(
                r.get("reason").and_then(Value::as_str),
                Some("deadline" | "entry_limit")
            )
        })
        .unwrap_or(rows_in.len());

    let mut rows: Vec<Value> = Vec::with_capacity(attempted);
    for (entry, row) in batch.iter().zip(rows_in.iter()).take(attempted) {
        let mut r_obj = row.as_object().cloned().unwrap_or_default();
        r_obj.insert(
            "source_file".to_string(),
            entry
                .get("source_file")
                .cloned()
                .unwrap_or_else(|| Value::String(String::new())),
        );
        r_obj.insert(
            "line".to_string(),
            entry.get("line").cloned().unwrap_or(Value::Null),
        );
        rows.push(Value::Object(r_obj));
    }

    let end = start + attempted;
    let current_cursor = format!("c1:{source_digest}:{start}");
    let skipped = rows
        .iter()
        .any(|r| r.get("status").and_then(Value::as_str) == Some("skipped"));
    let next_cursor: Value = if end < entries_total {
        Value::String(format!("c1:{source_digest}:{end}"))
    } else {
        Value::Null
    };
    let retry_cursor: Value = if skipped {
        Value::String(current_cursor.clone())
    } else {
        Value::Null
    };

    Ok(json!({
        "bib_files": plan.get("bib_files").cloned().unwrap_or_else(|| json!([])),
        "tex_files": plan.get("tex_files").cloned().unwrap_or_else(|| json!([])),
        "entries_total": entries_total,
        "verifications": rows,
        "duplicates": plan.get("duplicates").cloned().unwrap_or_else(|| json!([])),
        "undefined": plan.get("undefined").cloned().unwrap_or_else(|| json!([])),
        "unused": plan.get("unused").cloned().unwrap_or_else(|| json!([])),
        "bibliography": plan.get("bibliography").cloned().unwrap_or_else(|| json!({})),
        "source_digest": source_digest,
        "cursor": current_cursor,
        "next_cursor": next_cursor,
        "retry_cursor": retry_cursor,
        "coverage": {
            "start": start,
            "end": end,
            "remaining": entries_total.saturating_sub(end),
            "complete": start == 0 && end == entries_total && !skipped,
        },
    }))
}

/// Op: `format_citation_audit_card`
pub fn format_citation_audit_card(payload: &Value) -> PaperResult<Value> {
    let summary = payload.get("summary").unwrap_or(payload);
    let has_suspicious = summary
        .get("has_suspicious")
        .map(crate::paper_tools::py_truthy)
        .unwrap_or(false);
    if !has_suspicious {
        return Ok(Value::Null);
    }

    let mut suspicious: Vec<Value> = Vec::new();
    if let Some(arr) = summary.get("suspicious").and_then(Value::as_array) {
        for r in arr {
            let cit = r.get("citation").and_then(Value::as_object);
            let ev = r.get("evidence").and_then(Value::as_object);
            let doi = cit
                .and_then(|c| c.get("doi"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            let arxiv_id = cit
                .and_then(|c| c.get("arxiv_id"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            let title = cit
                .and_then(|c| c.get("title"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            let identifier = doi.or(arxiv_id).or(title).unwrap_or("(unknown)");
            let kind = if doi.is_some() {
                "DOI"
            } else if arxiv_id.is_some() {
                "arXiv"
            } else {
                "title"
            };
            suspicious.push(json!({
                "identifier": identifier,
                "kind": kind,
                "reason": ev.and_then(|e| e.get("reason")).and_then(Value::as_str).unwrap_or(""),
                "checked": ev.and_then(|e| e.get("checked")).and_then(Value::as_str).unwrap_or(""),
                "claimedTitle": ev.and_then(|e| e.get("claimed_title")).and_then(Value::as_str).unwrap_or(""),
                "matchedTitle": ev.and_then(|e| e.get("matched_title")).and_then(Value::as_str).unwrap_or(""),
            }));
        }
    }

    Ok(json!({
        "total": summary.get("total").cloned().unwrap_or_else(|| json!(0)),
        "counts": summary.get("counts").cloned().unwrap_or_else(|| json!({})),
        "suspicious": suspicious,
    }))
}

/// Op: `plan_arxiv_titles_batch`
pub fn plan_arxiv_titles_batch(payload: &Value) -> PaperResult<Value> {
    let raw_ids = payload
        .get("arxiv_ids")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut requested: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for (index, val) in raw_ids.iter().enumerate() {
        if index >= PAPER_TITLE_BATCH_MAX_IDS {
            return Err(PaperError::value_error(format!(
                "arXiv title batch accepts at most {PAPER_TITLE_BATCH_MAX_IDS} ids"
            )));
        }
        let normalized = normalize_arxiv_id(val);
        if !normalized.is_empty() && seen.insert(normalized.clone()) {
            requested.push(normalized);
        }
    }
    if requested.is_empty() {
        return Ok(json!({
            "requested": [],
            "url": "",
        }));
    }
    let joined = requested.join(",");
    // Python `urllib.parse.quote(s)` keeps unreserved ASCII + `/`.
    const PY_QUOTE_SET: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
        .remove(b'-')
        .remove(b'_')
        .remove(b'.')
        .remove(b'~')
        .remove(b'/');
    let id_list = percent_encoding::utf8_percent_encode(&joined, PY_QUOTE_SET).to_string();
    let url = format!(
        "{ARXIV_API_URL}?id_list={id_list}&start=0&max_results={}",
        requested.len()
    );
    Ok(json!({
        "requested": requested,
        "url": url,
    }))
}

/// Op: `parse_arxiv_atom_title`
pub fn parse_arxiv_atom_title(payload: &Value) -> PaperResult<Value> {
    let xml = payload.get("xml").and_then(Value::as_str).unwrap_or("");
    let _ =
        atom_feed_root_tag(xml).map_err(|_| PaperError::value_error("malformed arXiv Atom XML"))?;
    let Some(entry) = extract_xml_blocks(xml, "entry").into_iter().next() else {
        return Ok(Value::String(String::new()));
    };
    let title = strip_arxiv_text(&first_xml_tag_text(entry, "title"));
    Ok(Value::String(title))
}

/// Op: `parse_arxiv_atom_titles_batch`
pub fn parse_arxiv_atom_titles_batch(payload: &Value) -> PaperResult<Value> {
    let xml = payload.get("xml").and_then(Value::as_str).unwrap_or("");
    let _ =
        atom_feed_root_tag(xml).map_err(|_| PaperError::value_error("malformed arXiv Atom XML"))?;
    let requested_set: HashSet<String> = payload
        .get("requested")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();

    let mut titles = Map::new();
    for entry in extract_xml_blocks(xml, "entry") {
        let id_raw = first_xml_tag_text(entry, "id");
        let normalized = normalize_arxiv_id(&Value::String(id_raw));
        if normalized.is_empty() || !requested_set.contains(&normalized) {
            continue;
        }
        let title = strip_arxiv_text(&first_xml_tag_text(entry, "title"));
        if !title.is_empty() {
            titles.entry(normalized).or_insert(Value::String(title));
        }
    }
    Ok(Value::Object(titles))
}

#[cfg(test)]
mod tests;
