//! Turn-scoped grounded evidence ledger (`TurnEvidenceLedger`) for dual-channel
//! tool projection.
//!
//! Tools write two strictly separated views from one execution authority:
//! - **Model view**: high-signal, low-token text annotated with compact handles
//!   (`[S1]`, `[M1]`) on interactive surfaces (and byte-untouched on `Headless`).
//! - **Presentation view**: structured, URL-validated, owner-scoped metadata
//!   persisted on `TurnProjection.evidenceLedger` (never replayed into LLM history)
//!   so the browser renders streaming inline citation chips, a Sources drawer,
//!   and side-by-side media strips with zero extra model output tokens.

#![forbid(unsafe_code)]

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

const MAX_URL_CHARS: usize = 2048;
const MAX_TITLE_CHARS: usize = 1000;
const MAX_EXCERPT_CHARS: usize = 3800;
const MAX_PUBLISHER_CHARS: usize = 256;
const MAX_PUBLISHED_CHARS: usize = 128;
const MAX_SOURCE_CHARS: usize = 128;
const MAX_ALT_CHARS: usize = 1000;
const MAX_CAPTION_CHARS: usize = 1000;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct EvidenceSourceEntry {
    pub id: String,
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub publisher: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub published: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub excerpt: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fetched: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct EvidenceMediaEntry {
    pub id: String,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asset_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    pub alt: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub caption: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TurnEvidenceLedger {
    pub version: u32,
    pub sources: Vec<EvidenceSourceEntry>,
    pub media: Vec<EvidenceMediaEntry>,
}

impl Default for TurnEvidenceLedger {
    fn default() -> Self {
        Self {
            version: 1,
            sources: Vec::new(),
            media: Vec::new(),
        }
    }
}

/// Non-model side-channel metadata produced by one settled tool execution.
#[derive(Debug, Clone, Default)]
pub struct ToolEvidenceDelta {
    /// Structured per-call display rows for `toolRounds[i].results`.
    pub results: Option<Vec<Value>>,
    /// Full Turn-scoped `TurnEvidenceLedger` JSON snapshot for `TurnProjection.evidenceLedger`.
    pub ledger_snapshot: Option<Value>,
}

#[derive(Debug, Clone, Default)]
pub struct SourceDraft {
    pub url: String,
    pub title: String,
    pub publisher: Option<String>,
    pub published: Option<String>,
    pub excerpt: Option<String>,
    pub source: Option<String>,
    pub fetched: bool,
}

#[derive(Debug, Clone, Default)]
pub struct MediaDraft {
    pub asset_id: Option<String>,
    pub url: Option<String>,
    pub alt: String,
    pub caption: Option<String>,
    pub mime: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub source_id: Option<String>,
}

fn clamp_chars(raw: &str, max_chars: usize) -> String {
    let trimmed = raw.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_owned();
    }
    trimmed.chars().take(max_chars).collect()
}

fn opt_clamped(raw: Option<&str>, max_chars: usize) -> Option<String> {
    let text = raw?.trim();
    if text.is_empty() {
        return None;
    }
    Some(clamp_chars(text, max_chars))
}

struct HttpUrlParts<'a> {
    scheme: &'a str,
    host: &'a str,
    port: Option<&'a str>,
    path: &'a str,
    query: Option<&'a str>,
}

fn parse_http_url_parts(raw: &str) -> Option<HttpUrlParts<'_>> {
    let (scheme, rest) = if let Some(r) = raw
        .strip_prefix("https://")
        .or_else(|| raw.strip_prefix("HTTPS://"))
    {
        ("https", r)
    } else {
        let r = raw
            .strip_prefix("http://")
            .or_else(|| raw.strip_prefix("HTTP://"))?;
        ("http", r)
    };
    let rest_no_frag = rest.split('#').next().unwrap_or(rest);
    let auth_end = rest_no_frag.find(['/', '?']).unwrap_or(rest_no_frag.len());
    let authority = &rest_no_frag[..auth_end];
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let (host, port) =
        if let Some(bracket_end) = authority.strip_prefix('[').and_then(|s| s.find(']')) {
            let host = &authority[..=bracket_end + 1];
            let tail = &authority[bracket_end + 2..];
            let port = if let Some(p) = tail.strip_prefix(':') {
                if p.is_empty() || !p.chars().all(|c| c.is_ascii_digit()) {
                    return None;
                }
                Some(p)
            } else if tail.is_empty() {
                None
            } else {
                return None;
            };
            (host, port)
        } else if let Some((h, p)) = authority.rsplit_once(':') {
            if h.is_empty() || p.is_empty() || !p.chars().all(|c| c.is_ascii_digit()) {
                return None;
            }
            (h, Some(p))
        } else {
            (authority, None)
        };
    if host.is_empty()
        || host.starts_with('.')
        || host.ends_with('.')
        || host.contains("..")
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'[' | b']' | b':'))
    {
        return None;
    }
    let after_auth = &rest_no_frag[auth_end..];
    let (path, query) = match after_auth.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (after_auth, None),
    };
    Some(HttpUrlParts {
        scheme,
        host,
        port,
        path,
        query,
    })
}

/// Admit only clean absolute `http://` or `https://` URLs with no embedded
/// credentials, whitespace, control characters, or backslashes.
pub fn safe_http_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.chars().count() > MAX_URL_CHARS
        || trimmed
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '\\')
    {
        return None;
    }
    let parts = parse_http_url_parts(trimmed)?;
    let rest = trimmed
        .split_once("://")
        .map(|(_, r)| r)
        .unwrap_or_default();
    Some(format!("{}://{rest}", parts.scheme))
}

pub fn extract_domain(url: &str) -> Option<String> {
    let parts = parse_http_url_parts(url)?;
    let host = parts.host.to_ascii_lowercase();
    let stripped = host.strip_prefix("www.").unwrap_or(&host);
    if stripped.is_empty() {
        None
    } else {
        Some(clamp_chars(stripped, 256))
    }
}

fn canonical_dedup_key(url: &str) -> String {
    let Some(parts) = parse_http_url_parts(url) else {
        return url.to_ascii_lowercase();
    };
    let host_lower = parts.host.to_ascii_lowercase();
    let host = host_lower.strip_prefix("www.").unwrap_or(&host_lower);
    let port = parts.port.map(|p| format!(":{p}")).unwrap_or_default();
    let path = parts.path.trim_end_matches('/');
    let query = parts.query.map(|q| format!("?{q}")).unwrap_or_default();
    format!("{}://{host}{port}{path}{query}", parts.scheme)
}

fn is_valid_asset_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn is_safe_media_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.chars().count() > MAX_URL_CHARS
        || trimmed
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '\\')
    {
        return None;
    }
    if trimmed.starts_with("/api/response-assets/") || trimmed.starts_with("/api/images/") {
        return Some(trimmed.to_owned());
    }
    safe_http_url(trimmed)
}

impl TurnEvidenceLedger {
    pub fn is_empty(&self) -> bool {
        self.sources.is_empty() && self.media.is_empty()
    }

    pub fn from_projection_value(value: &Value) -> Option<Self> {
        let parsed: Self = serde_json::from_value(value.clone()).ok()?;
        if parsed.version != 1 {
            return None;
        }
        Some(parsed)
    }

    pub fn to_value(&self) -> Value {
        serde_json::to_value(self)
            .unwrap_or_else(|_| json!({"version": 1, "sources": [], "media": []}))
    }

    /// Upsert a grounded HTTP(S) source, deduplicating by canonical URL so
    /// searching and later fetching the same page merge into one stable `S#`.
    pub fn upsert_source(&mut self, tool_call_id: &str, draft: SourceDraft) -> Option<String> {
        let url = safe_http_url(&draft.url)?;
        let dedup = canonical_dedup_key(&url);
        let domain = extract_domain(&url);
        let title = {
            let t = clamp_chars(&draft.title, MAX_TITLE_CHARS);
            if t.is_empty() {
                domain
                    .clone()
                    .unwrap_or_else(|| clamp_chars(&url, MAX_TITLE_CHARS))
            } else {
                t
            }
        };
        let publisher =
            opt_clamped(draft.publisher.as_deref(), MAX_PUBLISHER_CHARS).or_else(|| domain.clone());
        let published = opt_clamped(draft.published.as_deref(), MAX_PUBLISHED_CHARS);
        let excerpt = opt_clamped(draft.excerpt.as_deref(), MAX_EXCERPT_CHARS);
        let source = opt_clamped(draft.source.as_deref(), MAX_SOURCE_CHARS);
        let call_id = opt_clamped(Some(tool_call_id), 256);

        if let Some(existing) = self
            .sources
            .iter_mut()
            .find(|entry| canonical_dedup_key(&entry.url) == dedup)
        {
            if draft.fetched {
                existing.fetched = Some(true);
            }
            // Upgrade generic domain-only title with a real page title.
            if !title.is_empty()
                && (existing.title.is_empty()
                    || existing.domain.as_deref() == Some(existing.title.as_str()))
            {
                existing.title = title;
            }
            if existing.published.is_none() && published.is_some() {
                existing.published = published;
            }
            if existing.source.is_none() && source.is_some() {
                existing.source = source;
            }
            if let Some(next_excerpt) = excerpt {
                let replace = existing
                    .excerpt
                    .as_ref()
                    .is_none_or(|prev| draft.fetched || next_excerpt.len() > prev.len());
                if replace {
                    existing.excerpt = Some(next_excerpt);
                }
            }
            return Some(existing.id.clone());
        }

        let id = format!("S{}", self.sources.len() + 1);
        self.sources.push(EvidenceSourceEntry {
            id: id.clone(),
            url,
            domain,
            title,
            publisher,
            published,
            excerpt,
            source,
            fetched: Some(draft.fetched),
            tool_call_id: call_id,
        });
        Some(id)
    }

    /// Upsert a verified image/media asset into the Turn ledger, returning `M#`.
    pub fn upsert_media(&mut self, tool_call_id: &str, draft: MediaDraft) -> Option<String> {
        let asset_id = draft
            .asset_id
            .as_deref()
            .map(str::trim)
            .filter(|id| is_valid_asset_id(id))
            .map(str::to_owned);
        let url = draft.url.as_deref().and_then(is_safe_media_url);
        if asset_id.is_none() && url.is_none() {
            return None;
        }
        let alt = {
            let a = clamp_chars(&draft.alt, MAX_ALT_CHARS);
            if a.is_empty() {
                "Image".to_owned()
            } else {
                a
            }
        };
        let caption = opt_clamped(draft.caption.as_deref(), MAX_CAPTION_CHARS);
        let mime = opt_clamped(draft.mime.as_deref(), 64);
        let source_id = draft
            .source_id
            .as_deref()
            .map(str::trim)
            .filter(|s| s.starts_with('S') && s[1..].chars().all(|c| c.is_ascii_digit()))
            .map(str::to_owned);
        let call_id = opt_clamped(Some(tool_call_id), 256);

        if let Some(existing) = self.media.iter_mut().find(|entry| {
            (asset_id.is_some() && entry.asset_id == asset_id)
                || (asset_id.is_none() && url.is_some() && entry.url == url)
        }) {
            if existing.caption.is_none() && caption.is_some() {
                existing.caption = caption;
            }
            if existing.width.is_none() && draft.width.is_some() {
                existing.width = draft.width;
            }
            if existing.height.is_none() && draft.height.is_some() {
                existing.height = draft.height;
            }
            return Some(existing.id.clone());
        }

        let id = format!("M{}", self.media.len() + 1);
        self.media.push(EvidenceMediaEntry {
            id: id.clone(),
            kind: "image".to_owned(),
            asset_id,
            url,
            alt,
            caption,
            mime,
            width: draft.width.filter(|w| *w >= 1 && *w <= 65536),
            height: draft.height.filter(|h| *h >= 1 && *h <= 65536),
            source_id,
            tool_call_id: call_id,
        });
        Some(id)
    }

    /// Ingest `web_search` output (Dossier + Search receipt or JSON), register
    /// every valid source in the ledger, optionally stamp `[S#]` handles into
    /// `modelText` with zero net token bloat, and produce structured frontend
    /// `toolRounds[i].results` rows.
    pub fn ingest_web_search_text(
        &mut self,
        tool_call_id: &str,
        text: &str,
        annotate_model_text: bool,
    ) -> (String, Vec<Value>) {
        // 1. JSON payload fast path (e.g. legacy or structured adapter outputs)
        if let Ok(parsed) = serde_json::from_str::<Value>(text.trim()) {
            let items = match &parsed {
                Value::Array(arr) => Some(arr.as_slice()),
                Value::Object(obj) => obj
                    .get("results")
                    .or_else(|| obj.get("items"))
                    .and_then(Value::as_array)
                    .map(Vec::as_slice),
                _ => None,
            };
            if let Some(items) = items {
                let mut rows = Vec::new();
                for item in items {
                    let Some(obj) = item.as_object() else {
                        continue;
                    };
                    let url = obj
                        .get("url")
                        .or_else(|| obj.get("href"))
                        .or_else(|| obj.get("link"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let title = obj.get("title").and_then(Value::as_str).unwrap_or("");
                    let snippet = obj
                        .get("snippet")
                        .or_else(|| obj.get("description"))
                        .or_else(|| obj.get("excerpt"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let source = obj
                        .get("source")
                        .or_else(|| obj.get("engine"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let published = obj
                        .get("published")
                        .or_else(|| obj.get("published_date"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let fetched = obj.get("fetched").and_then(Value::as_bool).unwrap_or(false);
                    if let Some(id) = self.upsert_source(
                        tool_call_id,
                        SourceDraft {
                            url: url.to_owned(),
                            title: title.to_owned(),
                            publisher: None,
                            published: (!published.is_empty()).then(|| published.to_owned()),
                            excerpt: (!snippet.is_empty()).then(|| snippet.to_owned()),
                            source: (!source.is_empty()).then(|| source.to_owned()),
                            fetched,
                        },
                    ) {
                        rows.push(self.source_row_json(&id));
                    }
                }
                return (text.to_owned(), rows);
            }
        }

        // 2. Native Rust plain-text search / evidence dossier format.
        let blocks = parse_web_search_blocks(text);
        if blocks.is_empty() {
            return (text.to_owned(), Vec::new());
        }

        let mut seen_ids: Vec<String> = Vec::new();
        let mut line_rewrites: HashMap<usize, String> = HashMap::new();
        for block in blocks {
            let ParsedSearchBlock {
                header_line_idx,
                header_kind,
                raw_header,
                draft,
            } = block;
            let Some(handle) = self.upsert_source(tool_call_id, draft) else {
                continue;
            };
            if !seen_ids.contains(&handle) {
                seen_ids.push(handle.clone());
            }
            if annotate_model_text {
                if let Some(rewritten) = rewrite_header_line(header_kind, &raw_header, &handle) {
                    line_rewrites.insert(header_line_idx, rewritten);
                }
            }
        }

        let annotated = if annotate_model_text && !line_rewrites.is_empty() {
            rewrite_lines(text, &line_rewrites)
        } else {
            text.to_owned()
        };
        let rows = seen_ids.iter().map(|id| self.source_row_json(id)).collect();
        (annotated, rows)
    }

    /// Ingest `web_fetch` / `fetch_url` output, upgrade/register the fetched
    /// source with `fetched: true` and extracted excerpt, optionally stamp a
    /// compact `Citation Handle: [S#]` header, and produce structured `results`.
    pub fn ingest_web_fetch_text(
        &mut self,
        tool_call_id: &str,
        requested_url: Option<&str>,
        text: &str,
        annotate_model_text: bool,
    ) -> (String, Vec<Value>) {
        // Unwrap approval-wrapped JSON envelope if present, preserving original string.
        if text.trim_start().starts_with('{') {
            if let Ok(mut parsed) = serde_json::from_str::<Value>(text.trim()) {
                if let Some(inner) = parsed
                    .get("output")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                {
                    let (rewritten, rows) = self.ingest_web_fetch_text(
                        tool_call_id,
                        requested_url,
                        &inner,
                        annotate_model_text,
                    );
                    if annotate_model_text && rewritten != inner {
                        if let Some(obj) = parsed.as_object_mut() {
                            obj.insert("output".into(), Value::String(rewritten));
                        }
                        return (parsed.to_string(), rows);
                    }
                    return (text.to_owned(), rows);
                }
            }
        }

        // Batch fetch sections separated by `=== <url> ===`
        let sections = split_batch_fetch_sections(text);
        if sections.len() > 1 {
            let mut out_sections = Vec::with_capacity(sections.len());
            let mut seen_ids = Vec::new();
            for (header_url, body) in sections {
                let draft = parse_single_fetch_section(Some(header_url.as_str()), &body);
                if let Some(draft) = draft {
                    if let Some(id) = self.upsert_source(tool_call_id, draft) {
                        if !seen_ids.contains(&id) {
                            seen_ids.push(id.clone());
                        }
                        if annotate_model_text {
                            out_sections.push(format!("=== {header_url} [{id}] ===\n{body}"));
                        } else {
                            out_sections.push(format!("=== {header_url} ===\n{body}"));
                        }
                        continue;
                    }
                }
                out_sections.push(format!("=== {header_url} ===\n{body}"));
            }
            let rows = seen_ids.iter().map(|id| self.source_row_json(id)).collect();
            let final_text = if annotate_model_text {
                out_sections.join("\n\n")
            } else {
                text.to_owned()
            };
            return (final_text, rows);
        }

        let Some(draft) = parse_single_fetch_section(requested_url, text) else {
            return (text.to_owned(), Vec::new());
        };
        let Some(id) = self.upsert_source(tool_call_id, draft) else {
            return (text.to_owned(), Vec::new());
        };
        let annotated = if annotate_model_text {
            format!("Citation Handle: [{id}]\n{text}")
        } else {
            text.to_owned()
        };
        (annotated, vec![self.source_row_json(&id)])
    }

    fn source_row_json(&self, id: &str) -> Value {
        let Some(entry) = self.sources.iter().find(|s| s.id == id) else {
            return json!({});
        };
        let mut row = Map::new();
        row.insert("sourceId".into(), json!(entry.id));
        row.insert("title".into(), json!(entry.title));
        row.insert("url".into(), json!(entry.url));
        if let Some(ref domain) = entry.domain {
            row.insert("domain".into(), json!(domain));
        }
        row.insert(
            "snippet".into(),
            json!(entry.excerpt.as_deref().unwrap_or("")),
        );
        row.insert(
            "source".into(),
            json!(entry
                .source
                .as_deref()
                .or(entry.publisher.as_deref())
                .unwrap_or("")),
        );
        if let Some(ref published) = entry.published {
            row.insert("published".into(), json!(published));
        }
        row.insert("fetched".into(), json!(entry.fetched.unwrap_or(false)));
        Value::Object(row)
    }
}

#[derive(Debug)]
struct ParsedSearchBlock {
    header_line_idx: usize,
    header_kind: SearchHeaderKind,
    raw_header: String,
    draft: SourceDraft,
}

#[derive(Debug, Clone, Copy)]
enum SearchHeaderKind {
    DossierHeading,
    NumberedReceipt,
}

fn rewrite_header_line(kind: SearchHeaderKind, raw_header: &str, handle: &str) -> Option<String> {
    match kind {
        SearchHeaderKind::DossierHeading => {
            let prefix = "### Evidence [";
            let rest = raw_header.strip_prefix(prefix)?;
            let close = rest.find(']')?;
            Some(format!("{prefix}{handle}{}", &rest[close..]))
        }
        SearchHeaderKind::NumberedReceipt => {
            let trimmed = raw_header.trim_start();
            let indent_len = raw_header.len() - trimmed.len();
            let indent = &raw_header[..indent_len];
            let rest = trimmed.strip_prefix('[')?;
            let close = rest.find(']')?;
            Some(format!("{indent}[{handle}{}", &rest[close..]))
        }
    }
}

fn rewrite_lines(text: &str, rewrites: &HashMap<usize, String>) -> String {
    let trailing_newline = text.ends_with('\n');
    let mut out: Vec<String> = text
        .lines()
        .enumerate()
        .map(|(idx, line)| {
            rewrites
                .get(&idx)
                .cloned()
                .unwrap_or_else(|| line.to_owned())
        })
        .collect();
    let mut joined = out.join("\n");
    if trailing_newline {
        joined.push('\n');
    }
    out.clear();
    joined
}

fn parse_dossier_header(line: &str) -> Option<String> {
    let rest = line.strip_prefix("### Evidence [")?;
    let close = rest.find(']')?;
    let inner = &rest[..close];
    if inner.is_empty()
        || !inner
            .trim_start_matches('S')
            .chars()
            .all(|c| c.is_ascii_digit())
    {
        return None;
    }
    let after = rest[close + 1..].trim();
    let title = after
        .strip_prefix('—')
        .or_else(|| after.strip_prefix('-'))
        .map(str::trim)
        .unwrap_or(after);
    Some(title.to_owned())
}

fn parse_numbered_receipt_header(line: &str) -> Option<String> {
    let trimmed = line.trim_start();
    let rest = trimmed.strip_prefix('[')?;
    let close = rest.find(']')?;
    let inner = &rest[..close];
    let digits = inner.strip_prefix('S').unwrap_or(inner);
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let title = rest[close + 1..].trim();
    if title.is_empty() {
        return None;
    }
    Some(title.to_owned())
}

fn parse_web_search_blocks(text: &str) -> Vec<ParsedSearchBlock> {
    let lines: Vec<&str> = text.lines().collect();
    let mut blocks = Vec::new();
    let mut i = 0usize;
    while i < lines.len() {
        let line = lines[i];
        let header = if let Some(title) = parse_dossier_header(line) {
            Some((SearchHeaderKind::DossierHeading, title))
        } else {
            parse_numbered_receipt_header(line)
                .map(|title| (SearchHeaderKind::NumberedReceipt, title))
        };
        let Some((kind, title)) = header else {
            i += 1;
            continue;
        };

        let header_idx = i;
        i += 1;
        let mut url = String::new();
        let mut source = None;
        let mut published = None;
        let mut excerpt_lines: Vec<String> = Vec::new();
        let fetched = matches!(kind, SearchHeaderKind::DossierHeading);

        while i < lines.len() {
            let cur = lines[i];
            if parse_dossier_header(cur).is_some()
                || parse_numbered_receipt_header(cur).is_some()
                || cur.starts_with("## ")
                || cur.trim() == "---"
            {
                break;
            }
            let trimmed = cur.trim();
            if let Some(u) = trimmed.strip_prefix("URL:") {
                if url.is_empty() {
                    url = u.trim().to_owned();
                }
            } else if let Some(s) = trimmed.strip_prefix("Source:") {
                let s = s.trim();
                if !s.is_empty() && source.is_none() {
                    source = Some(s.to_owned());
                }
            } else if let Some(p) = trimmed
                .strip_prefix("Published:")
                .or_else(|| trimmed.strip_prefix("Date:"))
            {
                let p = p.trim();
                if !p.is_empty() && published.is_none() {
                    published = Some(p.to_owned());
                }
            } else if let Some(s) = trimmed
                .strip_prefix("Summary:")
                .or_else(|| trimmed.strip_prefix("Snippet:"))
                .or_else(|| trimmed.strip_prefix("Excerpt:"))
            {
                let s = s.trim();
                if !s.is_empty() {
                    excerpt_lines.push(s.to_owned());
                }
            } else if let Some(q) = trimmed.strip_prefix("> ") {
                let q = q.trim();
                if !q.is_empty() {
                    excerpt_lines.push(q.to_owned());
                }
            } else if !trimmed.is_empty()
                && !trimmed.starts_with("Facets:")
                && !trimmed.starts_with("Authority:")
                && !trimmed.starts_with("Heading:")
                && !trimmed.starts_with("Via:")
                && !trimmed.starts_with("Excerpts:")
                && !trimmed.starts_with("Matched:")
                && !url.is_empty()
                && excerpt_lines.len() < 4
            {
                excerpt_lines.push(trimmed.to_owned());
            }
            i += 1;
        }

        if !url.is_empty() {
            let excerpt = if excerpt_lines.is_empty() {
                None
            } else {
                Some(excerpt_lines.join(" "))
            };
            blocks.push(ParsedSearchBlock {
                header_line_idx: header_idx,
                header_kind: kind,
                raw_header: line.to_owned(),
                draft: SourceDraft {
                    url,
                    title,
                    publisher: None,
                    published,
                    excerpt,
                    source,
                    fetched,
                },
            });
        }
    }
    blocks
}

fn split_batch_fetch_sections(text: &str) -> Vec<(String, String)> {
    let mut sections: Vec<(String, Vec<&str>)> = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(inner) = trimmed
            .strip_prefix("=== ")
            .and_then(|s| s.strip_suffix(" ==="))
        {
            let target = inner.trim();
            if target.starts_with("http://") || target.starts_with("https://") {
                sections.push((target.to_owned(), Vec::new()));
                continue;
            }
        }
        if let Some((_, body)) = sections.last_mut() {
            body.push(line);
        }
    }
    sections
        .into_iter()
        .map(|(url, lines)| (url, lines.join("\n").trim().to_owned()))
        .collect()
}

fn parse_single_fetch_section(requested_url: Option<&str>, text: &str) -> Option<SourceDraft> {
    let mut url = requested_url.unwrap_or("").trim().to_owned();
    let mut title = String::new();
    let mut published = None;
    let mut body_start = 0usize;
    let lines: Vec<&str> = text.lines().collect();

    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            body_start = idx + 1;
            break;
        }
        if let Some(u) = trimmed.strip_prefix("URL:") {
            let u = u.trim();
            if !u.is_empty() {
                url = u.to_owned();
            }
        } else if let Some(t) = trimmed.strip_prefix("Title:") {
            let t = t.trim();
            if !t.is_empty() {
                title = t.to_owned();
            }
        } else if let Some(p) = trimmed.strip_prefix("Published:") {
            let p = p.trim();
            if !p.is_empty() {
                published = Some(p.to_owned());
            }
        } else if !trimmed.contains(':') {
            body_start = idx;
            break;
        }
    }

    if url.is_empty() {
        return None;
    }

    let excerpt_text: String = lines
        .get(body_start..)
        .unwrap_or_default()
        .iter()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty() && !l.starts_with("Evidence:"))
        .take(8)
        .collect::<Vec<_>>()
        .join("\n");

    Some(SourceDraft {
        url,
        title,
        publisher: None,
        published,
        excerpt: (!excerpt_text.is_empty()).then(|| clamp_chars(&excerpt_text, MAX_EXCERPT_CHARS)),
        source: Some("web_fetch".to_owned()),
        fetched: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deduplicates_urls_across_search_and_fetch_and_upgrades_metadata() {
        let mut ledger = TurnEvidenceLedger::default();
        let search_text = "\
## Evidence dossier
Query: rust async closures

### Evidence [1] — Rust 1.85 Release Notes
URL: https://www.blog.rust-lang.org/2025/02/20/Rust-1.85.0/
Source: official
Published: 2025-02-20
> Async closures are now stabilized in Rust 1.85.

---

## Search receipt

[1] Rust 1.85 Release Notes
    URL: https://blog.rust-lang.org/2025/02/20/Rust-1.85.0
    Source: Bing
    Summary: Official announcement for Rust 1.85.

[2] Tokio Documentation
    URL: https://tokio.rs/tokio/tutorial
    Source: Bing
    Summary: Async runtime tutorial for Rust.
";
        let (annotated, rows) = ledger.ingest_web_search_text("call-1", search_text, true);
        assert!(annotated.contains("### Evidence [S1] — Rust 1.85 Release Notes"));
        assert!(annotated.contains("[S1] Rust 1.85 Release Notes"));
        assert!(annotated.contains("[S2] Tokio Documentation"));
        assert_eq!(ledger.sources.len(), 2);
        assert_eq!(ledger.sources[0].id, "S1");
        assert_eq!(
            ledger.sources[0].domain.as_deref(),
            Some("blog.rust-lang.org")
        );
        assert_eq!(ledger.sources[0].fetched, Some(true));
        assert_eq!(ledger.sources[1].id, "S2");
        assert_eq!(ledger.sources[1].fetched, Some(false));
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["sourceId"], "S1");
        assert_eq!(rows[1]["sourceId"], "S2");

        // Now fetch S2: must reuse S2 and upgrade `fetched` to true with excerpt.
        let fetch_text = "\
URL: https://tokio.rs/tokio/tutorial/
Status: 200 OK
Title: Tokio Tutorial — Getting Started
Content-Type: text/html

Tokio is an asynchronous runtime for the Rust programming language.";
        let (annotated_fetch, fetch_rows) = ledger.ingest_web_fetch_text(
            "call-2",
            Some("https://tokio.rs/tokio/tutorial/"),
            fetch_text,
            true,
        );
        assert!(annotated_fetch
            .starts_with("Citation Handle: [S2]\nURL: https://tokio.rs/tokio/tutorial/"));
        assert_eq!(ledger.sources.len(), 2);
        assert_eq!(ledger.sources[1].id, "S2");
        assert_eq!(ledger.sources[1].fetched, Some(true));
        assert!(ledger.sources[1]
            .excerpt
            .as_deref()
            .unwrap()
            .contains("asynchronous runtime"));
        assert_eq!(fetch_rows[0]["sourceId"], "S2");
        assert_eq!(fetch_rows[0]["fetched"], true);
    }

    #[test]
    fn headless_mode_leaves_model_text_byte_identical_while_extracting_results() {
        let mut ledger = TurnEvidenceLedger::default();
        let raw = "[1] Example\n    URL: https://example.org/doc\n    Summary: Clean summary.\n";
        let (out, rows) = ledger.ingest_web_search_text("call-h", raw, false);
        assert_eq!(out, raw);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["url"], "https://example.org/doc");
    }

    #[test]
    fn rejects_unsafe_urls_and_registers_owned_media() {
        let mut ledger = TurnEvidenceLedger::default();
        for bad in [
            "javascript:alert(1)",
            "file:///etc/passwd",
            "https://user:pass@example.org/secret",
            "https://example.org/\nnewline",
        ] {
            assert!(ledger
                .upsert_source(
                    "call-bad",
                    SourceDraft {
                        url: bad.into(),
                        title: "Bad".into(),
                        ..Default::default()
                    }
                )
                .is_none());
        }
        assert!(ledger.sources.is_empty());

        let m1 = ledger
            .upsert_media(
                "call-img-1",
                MediaDraft {
                    asset_id: Some("asset_a1b2c3d4_png".into()),
                    url: Some("/api/response-assets/asset_a1b2c3d4_png".into()),
                    alt: "Benchmark chart".into(),
                    width: Some(1280),
                    height: Some(720),
                    mime: Some("image/png".into()),
                    ..Default::default()
                },
            )
            .expect("valid media");
        assert_eq!(m1, "M1");
        // Duplicate asset_id returns M1 instead of allocating M2.
        let m1_dup = ledger
            .upsert_media(
                "call-img-2",
                MediaDraft {
                    asset_id: Some("asset_a1b2c3d4_png".into()),
                    alt: "Benchmark chart".into(),
                    ..Default::default()
                },
            )
            .expect("dedup media");
        assert_eq!(m1_dup, "M1");
        assert_eq!(ledger.media.len(), 1);
    }
}
