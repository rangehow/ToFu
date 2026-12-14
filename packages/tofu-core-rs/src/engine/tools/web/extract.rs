use std::collections::HashMap;
use std::io::{Read, Write};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

use flate2::read::{DeflateDecoder, ZlibDecoder};
use tofu_resource_fabric::network::public_page::is_forbidden_hostname;
use tofu_search_native::readability::{
    decode_html_bytes, extract_readable_document, parse_charset_from_ct,
};

use crate::engine::cancel::CancelToken;

use super::http_wire::*;

pub(super) fn decode_html_entities(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '&' {
            out.push(ch);
            continue;
        }
        let mut entity = String::new();
        let mut closed = false;
        while let Some(&next) = chars.peek() {
            if next == ';' {
                chars.next();
                closed = true;
                break;
            }
            if entity.len() >= 12 || !next.is_ascii_alphanumeric() && next != '#' {
                break;
            }
            entity.push(next);
            chars.next();
        }
        if !closed {
            out.push('&');
            out.push_str(&entity);
            continue;
        }
        match entity.as_str() {
            "amp" => out.push('&'),
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "quot" => out.push('"'),
            "apos" | "#39" => out.push('\''),
            "nbsp" => out.push(' '),
            num if num.starts_with("#x") || num.starts_with("#X") => {
                if let Ok(code) = u32::from_str_radix(&num[2..], 16) {
                    if let Some(c) = char::from_u32(code) {
                        out.push(c);
                        continue;
                    }
                }
                out.push('&');
                out.push_str(&entity);
                out.push(';');
            }
            num if num.starts_with('#') => {
                if let Ok(code) = num[1..].parse::<u32>() {
                    if let Some(c) = char::from_u32(code) {
                        out.push(c);
                        continue;
                    }
                }
                out.push('&');
                out.push_str(&entity);
                out.push(';');
            }
            _ => {
                out.push('&');
                out.push_str(&entity);
                out.push(';');
            }
        }
    }
    out
}

/// Pure-Rust HTML-to-readable-text extractor used when `tofu-search-cli` is
/// unavailable or returns null. Strips script/style/svg/comments and normalizes
/// block boundaries and HTML entities.
pub fn extract_html_fallback(html: &str) -> (Option<String>, String) {
    let lower = html.to_ascii_lowercase();
    let title = lower.find("<title").and_then(|start| {
        let open_end = lower[start..].find('>')? + start + 1;
        let close = lower[open_end..].find("</title>")? + open_end;
        let raw = decode_html_entities(&html[open_end..close]);
        let trimmed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
        (!trimmed.is_empty()).then_some(trimmed)
    });

    let mut stripped = String::with_capacity(html.len() / 2 + 64);
    let bytes = html.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            // Skip HTML comments <!-- ... -->
            if html[i..].starts_with("<!--") {
                if let Some(end) = html[i + 4..].find("-->") {
                    i = i + 4 + end + 3;
                    continue;
                }
                break;
            }
            let tag_end = html[i..].find('>').map(|off| i + off);
            let Some(end_idx) = tag_end else {
                break;
            };
            let tag_inner = html[i + 1..end_idx].trim();
            let tag_name = tag_inner
                .trim_start_matches('/')
                .split(|c: char| c.is_ascii_whitespace() || c == '/')
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            let is_closing = tag_inner.starts_with('/');
            if !is_closing && matches!(tag_name.as_str(), "script" | "style" | "noscript" | "svg") {
                let close_needle = format!("</{tag_name}");
                let search_from = end_idx + 1;
                if let Some(rel) = lower[search_from..].find(&close_needle) {
                    let close_start = search_from + rel;
                    if let Some(rel_end) = html[close_start..].find('>') {
                        i = close_start + rel_end + 1;
                        continue;
                    }
                }
                break;
            }
            if matches!(
                tag_name.as_str(),
                "p" | "br"
                    | "div"
                    | "section"
                    | "article"
                    | "main"
                    | "li"
                    | "tr"
                    | "h1"
                    | "h2"
                    | "h3"
                    | "h4"
                    | "h5"
                    | "h6"
                    | "blockquote"
                    | "pre"
            ) {
                stripped.push('\n');
            } else {
                stripped.push(' ');
            }
            i = end_idx + 1;
            continue;
        }
        if let Some(ch) = html[i..].chars().next() {
            stripped.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }

    let decoded = decode_html_entities(&stripped);
    let mut lines = Vec::new();
    for line in decoded.lines() {
        let collapsed = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if !collapsed.is_empty() {
            lines.push(collapsed);
        }
    }
    (title, lines.join("\n"))
}

pub(in crate::engine::tools) fn truncate_chars(text: &str, max_chars: usize) -> (String, bool) {
    if max_chars == 0 {
        return (String::new(), !text.is_empty());
    }
    match text.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => (text[..byte_idx].to_owned(), true),
        None => (text.to_owned(), false),
    }
}

pub(in crate::engine::tools) struct ReadablePage {
    pub title: Option<String>,
    pub published: String,
    pub text: String,
    pub is_html: bool,
}

/// Pure-Rust ZIP reader + OOXML (`DOCX`, `PPTX`, `XLSX`) text extractor.
/// Returns `Some(markdown)` for valid Office OpenXML archives, or `None` for
/// ordinary binary ZIP archives so binary responses stay fail-closed.
pub(super) fn extract_ooxml_text_bytes(bytes: &[u8]) -> Option<String> {
    if bytes.len() < 30 || !bytes.starts_with(b"PK\x03\x04") {
        return None;
    }
    let mut entries: HashMap<String, Vec<u8>> = HashMap::new();
    let mut pos = 0usize;
    let mut count = 0usize;
    let mut total_unpacked = 0usize;
    while pos + 30 <= bytes.len() && count < 512 {
        if &bytes[pos..pos + 4] != b"PK\x03\x04" {
            break;
        }
        let flags = u16::from_le_bytes([bytes[pos + 6], bytes[pos + 7]]);
        let method = u16::from_le_bytes([bytes[pos + 8], bytes[pos + 9]]);
        let comp_size = u32::from_le_bytes([
            bytes[pos + 18],
            bytes[pos + 19],
            bytes[pos + 20],
            bytes[pos + 21],
        ]) as usize;
        let name_len = u16::from_le_bytes([bytes[pos + 26], bytes[pos + 27]]) as usize;
        let extra_len = u16::from_le_bytes([bytes[pos + 28], bytes[pos + 29]]) as usize;
        let data_start = pos + 30 + name_len + extra_len;
        if data_start > bytes.len() {
            break;
        }
        let name = String::from_utf8_lossy(&bytes[pos + 30..pos + 30 + name_len]).into_owned();
        let data_end = if (flags & 0x08) != 0 && comp_size == 0 {
            bytes[data_start..]
                .windows(4)
                .position(|w| w == b"PK\x07\x08" || w == b"PK\x03\x04" || w == b"PK\x01\x02")
                .map(|off| data_start + off)
                .unwrap_or(bytes.len())
        } else {
            data_start.saturating_add(comp_size)
        };
        if data_end > bytes.len() {
            break;
        }
        let want_entry = name == "word/document.xml"
            || name == "xl/sharedStrings.xml"
            || (name.starts_with("xl/worksheets/sheet") && name.ends_with(".xml"))
            || (name.starts_with("ppt/slides/slide") && name.ends_with(".xml"));
        if want_entry {
            let slice = &bytes[data_start..data_end];
            let decoded = match method {
                0 => Some(slice.to_vec()),
                8 => {
                    let mut out = Vec::new();
                    let mut dec = DeflateDecoder::new(slice).take(4 * 1024 * 1024);
                    dec.read_to_end(&mut out).ok().map(|_| out)
                }
                _ => None,
            };
            if let Some(buf) = decoded {
                total_unpacked = total_unpacked.saturating_add(buf.len());
                if total_unpacked <= 16 * 1024 * 1024 {
                    entries.insert(name, buf);
                }
            }
        }
        pos = data_end;
        if pos + 4 <= bytes.len() && &bytes[pos..pos + 4] == b"PK\x07\x08" {
            pos = (pos + 16).min(bytes.len());
        }
        count += 1;
    }

    fn xml_decode(s: &str) -> String {
        s.replace("&amp;", "&")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&apos;", "'")
    }

    fn extract_xml_tag_texts(xml: &str, open_tag: &str, close_tag: &str, sep: &str) -> String {
        let mut out = Vec::new();
        let mut cur = xml;
        while let Some(start) = cur.find(open_tag) {
            let after = &cur[start + open_tag.len()..];
            let Some(gt) = after.find('>') else { break };
            let body_start = &after[gt + 1..];
            let Some(end) = body_start.find(close_tag) else {
                break;
            };
            let txt = xml_decode(&body_start[..end]);
            let trimmed = txt.trim();
            if !trimmed.is_empty() {
                out.push(trimmed.to_owned());
            }
            cur = &body_start[end + close_tag.len()..];
        }
        out.join(sep)
    }

    if let Some(doc_xml) = entries.get("word/document.xml") {
        let xml = String::from_utf8_lossy(doc_xml);
        let mut paragraphs = Vec::new();
        for para in xml.split("</w:p>") {
            let text = extract_xml_tag_texts(para, "<w:t", "</w:t>", "");
            if !text.trim().is_empty() {
                paragraphs.push(text);
            }
        }
        let joined = paragraphs.join("\n\n");
        if !joined.trim().is_empty() {
            return Some(joined);
        }
    }

    let mut slide_keys: Vec<&String> = entries
        .keys()
        .filter(|k| k.starts_with("ppt/slides/slide") && k.ends_with(".xml"))
        .collect();
    if !slide_keys.is_empty() {
        slide_keys.sort();
        let mut slides = Vec::new();
        for (idx, key) in slide_keys.into_iter().enumerate() {
            let xml = String::from_utf8_lossy(&entries[key]);
            let text = extract_xml_tag_texts(&xml, "<a:t", "</a:t>", " ");
            if !text.trim().is_empty() {
                slides.push(format!("## Slide {}\n{}", idx + 1, text));
            }
        }
        if !slides.is_empty() {
            return Some(slides.join("\n\n"));
        }
    }

    let mut sheet_keys: Vec<&String> = entries
        .keys()
        .filter(|k| k.starts_with("xl/worksheets/sheet") && k.ends_with(".xml"))
        .collect();
    if !sheet_keys.is_empty() || entries.contains_key("xl/sharedStrings.xml") {
        let mut shared = Vec::new();
        if let Some(ss) = entries.get("xl/sharedStrings.xml") {
            let xml = String::from_utf8_lossy(ss);
            for si in xml.split("</si>") {
                let text = extract_xml_tag_texts(si, "<t", "</t>", "");
                if !text.is_empty() {
                    shared.push(text);
                }
            }
        }
        sheet_keys.sort();
        let mut out_sheets = Vec::new();
        for (idx, key) in sheet_keys.into_iter().enumerate() {
            let xml = String::from_utf8_lossy(&entries[key]);
            let mut rows = Vec::new();
            for row_xml in xml.split("</row>") {
                let mut cells = Vec::new();
                for cell in row_xml.split("</c>") {
                    if !cell.contains("<c ") {
                        continue;
                    }
                    let is_shared = cell.contains("t=\"s\"");
                    let val = extract_xml_tag_texts(cell, "<v", "</v>", "");
                    if val.is_empty() {
                        continue;
                    }
                    if is_shared {
                        if let Ok(si) = val.trim().parse::<usize>() {
                            if let Some(s) = shared.get(si) {
                                cells.push(s.clone());
                                continue;
                            }
                        }
                    }
                    cells.push(val);
                }
                if !cells.is_empty() {
                    rows.push(cells.join("\t"));
                }
            }
            if !rows.is_empty() {
                out_sheets.push(format!("## Sheet {}\n{}", idx + 1, rows.join("\n")));
            }
        }
        if !out_sheets.is_empty() {
            return Some(out_sheets.join("\n\n"));
        }
        if !shared.is_empty() {
            return Some(shared.join("\n"));
        }
    }
    None
}

/// Extract readable text from a PDF byte buffer. Prefers `pdftotext` when
/// installed, falling back to a pure-Rust PDF FlateDecode + `BT..ET` `Tj`/`TJ`
/// operator extractor. Returns `None` when the PDF contains no readable text.
pub(super) fn extract_pdf_text_bytes(bytes: &[u8]) -> Option<String> {
    if !bytes.starts_with(b"%PDF-") {
        return None;
    }
    if let Ok(mut child) = std::process::Command::new("pdftotext")
        .args(["-enc", "UTF-8", "-", "-"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(bytes);
        }
        if let Ok(out) = child.wait_with_output() {
            if out.status.success() {
                let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
                if !text.is_empty() {
                    return Some(text);
                }
            }
        }
    }

    fn extract_pdf_text_ops(stream_text: &str, out: &mut Vec<String>) {
        if !(stream_text.contains("Tj") || stream_text.contains("TJ")) {
            return;
        }
        let bytes = stream_text.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] == b'(' {
                let mut s = String::new();
                i += 1;
                let mut depth = 1usize;
                while i < bytes.len() && depth > 0 {
                    let b = bytes[i];
                    if b == b'\\' && i + 1 < bytes.len() {
                        i += 1;
                        match bytes[i] {
                            b'n' => s.push('\n'),
                            b'r' => s.push('\r'),
                            b't' => s.push('\t'),
                            other => s.push(other as char),
                        }
                    } else if b == b'(' {
                        depth += 1;
                        s.push('(');
                    } else if b == b')' {
                        depth -= 1;
                        if depth > 0 {
                            s.push(')');
                        }
                    } else if (0x20..=0x7e).contains(&b) {
                        s.push(b as char);
                    }
                    i += 1;
                }
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    out.push(trimmed.to_owned());
                }
            } else {
                i += 1;
            }
        }
    }

    let mut pieces = Vec::new();
    let mut pos = 0usize;
    while let Some(rel) = bytes[pos..].windows(6).position(|w| w == b"stream") {
        let mut start = pos + rel + 6;
        if bytes.get(start) == Some(&b'\r') {
            start += 1;
        }
        if bytes.get(start) == Some(&b'\n') {
            start += 1;
        }
        let Some(end_rel) = bytes[start..].windows(9).position(|w| w == b"endstream") else {
            break;
        };
        let end = start + end_rel;
        let raw_stream = &bytes[start..end];
        let mut inflated = Vec::new();
        let decoded = if ZlibDecoder::new(raw_stream)
            .take(2 * 1024 * 1024)
            .read_to_end(&mut inflated)
            .is_ok()
            && !inflated.is_empty()
        {
            String::from_utf8_lossy(&inflated).into_owned()
        } else {
            String::from_utf8_lossy(raw_stream).into_owned()
        };
        extract_pdf_text_ops(&decoded, &mut pieces);
        pos = end + 9;
    }
    let combined = pieces.join(" ");
    let cleaned = combined.split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.len() >= 8 {
        Some(cleaned)
    } else {
        None
    }
}

pub(super) fn find_headless_chromium_binary() -> Option<&'static str> {
    static BIN: OnceLock<Option<String>> = OnceLock::new();
    BIN.get_or_init(|| {
        for candidate in [
            "chromium",
            "chromium-browser",
            "google-chrome",
            "google-chrome-stable",
        ] {
            if let Ok(path_var) = std::env::var("PATH") {
                for dir in std::env::split_paths(&path_var) {
                    let full = dir.join(candidate);
                    if full.is_file() {
                        return Some(full.to_string_lossy().into_owned());
                    }
                }
            }
        }
        None
    })
    .as_deref()
}

/// Isolated Headless Chromium fallback reader for JS-rendered SPA pages when
/// no browser extension is attached. Never runs on loopback/private URLs.
pub(super) fn try_headless_chromium_render(url: &str, cancel: &CancelToken) -> Option<String> {
    if cancel.is_cancelled() {
        return None;
    }
    let parsed = url::Url::parse(url).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let host = parsed.host_str()?;
    if host == "localhost" || host == "127.0.0.1" || host == "::1" || is_forbidden_hostname(host) {
        return None;
    }
    let bin = find_headless_chromium_binary()?;
    let tmp_profile = std::env::temp_dir().join(format!(
        "tofu-headless-spa-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::create_dir_all(&tmp_profile);
    let mut child = std::process::Command::new(bin)
        .args([
            "--headless=new",
            "--disable-gpu",
            "--no-sandbox",
            "--disable-dev-shm-usage",
            "--disable-extensions",
            "--virtual-time-budget=4000",
            "--dump-dom",
        ])
        .arg(format!("--user-data-dir={}", tmp_profile.display()))
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + Duration::from_secs(12);
    let mut stdout_pipe = child.stdout.take();
    let reader = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut pipe) = stdout_pipe {
            let _ = pipe.take(4 * 1024 * 1024).read_to_end(&mut buf);
        }
        buf
    });
    let exited = loop {
        if cancel.is_cancelled() || Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            break false;
        }
        match child.try_wait() {
            Ok(Some(status)) => break status.success(),
            Ok(None) => thread::sleep(Duration::from_millis(40)),
            Err(_) => break false,
        }
    };
    let bytes = reader.join().unwrap_or_default();
    let _ = std::fs::remove_dir_all(&tmp_profile);
    if !exited || bytes.is_empty() {
        return None;
    }
    let dom = String::from_utf8_lossy(&bytes).into_owned();
    (!dom.trim().is_empty()).then_some(dom)
}

pub(in crate::engine::tools) fn readable_page(
    resp: &HttpResponse,
    cancel: &CancelToken,
) -> Result<ReadablePage, String> {
    if cancel.is_cancelled() {
        return Err("__cancelled__".into());
    }
    let content_type = resp
        .content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if resp.status >= 400 {
        let preview = String::from_utf8_lossy(&resp.body);
        let (short, _) = truncate_chars(&preview, 500);
        return Err(format!(
            "HTTP {} fetching {}: {}",
            resp.status, resp.final_url, short
        ));
    }
    // Extract readable text from PDF and Office OpenXML (DOCX/PPTX/XLSX) URLs
    // before falling through to binary rejection.
    if resp.body.starts_with(b"%PDF-") || content_type == "application/pdf" {
        if let Some(pdf_text) = extract_pdf_text_bytes(&resp.body) {
            return Ok(ReadablePage {
                title: None,
                published: String::new(),
                text: pdf_text,
                is_html: false,
            });
        }
    }
    let is_ooxml_ct = content_type.starts_with("application/vnd.openxmlformats-officedocument.");
    if is_ooxml_ct || resp.body.starts_with(b"PK\x03\x04") {
        if let Some(office_text) = extract_ooxml_text_bytes(&resp.body) {
            return Ok(ReadablePage {
                title: None,
                published: String::new(),
                text: office_text,
                is_html: false,
            });
        }
    }
    if resp.body.starts_with(b"%PDF-")
        || matches!(content_type.as_str(), "application/pdf" | "application/zip")
        || is_ooxml_ct
        || (content_type != "image/svg+xml"
            && ["image/", "audio/", "video/"]
                .iter()
                .any(|prefix| content_type.starts_with(prefix)))
    {
        return Err(format!(
            "URL: {}\nStatus: {}\nContent-Type: {}\nNo text was extracted from this binary response. Use a document reader or find an original text or HTML edition.",
            resp.final_url, resp.status, resp.content_type
        ));
    }
    let charset = parse_charset_from_ct(&resp.content_type);
    let (raw_text, _) = decode_html_bytes(&resp.body, charset.as_deref());
    let is_html = resp.content_type.to_ascii_lowercase().contains("html")
        || raw_text.trim_start().starts_with("<!")
        || raw_text.trim_start().starts_with("<html");

    let (title, text, published) = if is_html {
        let mut document = extract_readable_document(&raw_text, &resp.final_url, None, true);
        if document.quality.needs_js_rendering
            && !document.quality.is_login_wall
            && !document.quality.is_bot_challenge
        {
            if let Some(rendered_dom) = try_headless_chromium_render(&resp.final_url, cancel) {
                let rendered_doc =
                    extract_readable_document(&rendered_dom, &resp.final_url, None, true);
                if rendered_doc
                    .text
                    .as_deref()
                    .is_some_and(|t| !t.trim().is_empty())
                    && !rendered_doc.quality.needs_js_rendering
                {
                    document = rendered_doc;
                }
            }
        }
        let issue = if document.quality.is_login_wall || document.quality.is_bot_challenge {
            Some("The page requires sign-in or an access check.")
        } else if document.quality.needs_js_rendering {
            Some("The page requires browser rendering to read its content.")
        } else {
            None
        };
        if let Some(issue) = issue {
            return Err(format!(
                "URL: {}\nStatus: {}\n{issue} Try the paired browser if available.",
                resp.final_url, resp.status
            ));
        }
        match document.text.filter(|text| !text.trim().is_empty()) {
            Some(text) => (
                Some(document.metadata.title).filter(|title| !title.is_empty()),
                text,
                document.metadata.publish_date,
            ),
            None => {
                let (title, text) = extract_html_fallback(&raw_text);
                (title, text, String::new())
            }
        }
    } else {
        (None, raw_text, String::new())
    };

    if cancel.is_cancelled() {
        return Err("__cancelled__".into());
    }
    Ok(ReadablePage {
        title,
        published,
        text,
        is_html,
    })
}
