//! Bounded pure-Rust PPTX package validator (`lib/slides/pptx_qa.py`).
//!
//! Zero `unsafe`, bounded ZIP decompression (stored + deflate via `flate2` +
//! `crc32fast`), and a strict non-entity-expanding namespace-aware XML parser
//! that rejects DTDs / entity declarations (`<!DOCTYPE`, `<!ENTITY`).

use flate2::read::DeflateDecoder;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::Read;

const MAX_PACKAGE_BYTES: u64 = 256 * 1024 * 1024;
const MAX_UNPACKED_BYTES: u64 = 512 * 1024 * 1024;
const MAX_XML_BYTES: u64 = 8 * 1024 * 1024;
const MAX_TOTAL_XML_BYTES: u64 = 32 * 1024 * 1024;
const MAX_PART_BYTES: u64 = 128 * 1024 * 1024;
const MAX_PARTS: usize = 10_000;

const NS_P: &str = "http://schemas.openxmlformats.org/presentationml/2006/main";
const NS_A: &str = "http://schemas.openxmlformats.org/drawingml/2006/main";
const NS_C: &str = "http://schemas.openxmlformats.org/drawingml/2006/chart";
const NS_R: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
const NS_REL: &str = "http://schemas.openxmlformats.org/package/2006/relationships";
const NS_CT: &str = "http://schemas.openxmlformats.org/package/2006/content-types";
const NS_MC: &str = "http://schemas.openxmlformats.org/markup-compatibility/2006";

fn clark(ns: &str, local: &str) -> String {
    format!("{{{ns}}}{local}")
}

fn posix_normpath(path: &str) -> String {
    if path.is_empty() {
        return ".".to_string();
    }
    let initial_slashes = if path.starts_with('/') {
        if path.starts_with("//") && !path.starts_with("///") {
            2
        } else {
            1
        }
    } else {
        0
    };
    let mut comps: Vec<&str> = Vec::new();
    for comp in path.split('/') {
        if comp.is_empty() || comp == "." {
            continue;
        }
        if comp != ".." || (initial_slashes == 0 && comps.is_empty()) || comps.last() == Some(&"..")
        {
            comps.push(comp);
        } else if !comps.is_empty() {
            comps.pop();
        }
    }
    let mut out = "/".repeat(initial_slashes);
    out.push_str(&comps.join("/"));
    if out.is_empty() {
        ".".to_string()
    } else {
        out
    }
}

fn posix_split(path: &str) -> (&str, &str) {
    match path.rfind('/') {
        None => ("", path),
        Some(idx) => {
            let head = &path[..idx];
            let tail = &path[idx + 1..];
            if head.is_empty() {
                ("/", tail)
            } else {
                (head, tail)
            }
        }
    }
}

fn posix_join(base: &str, rel: &str) -> String {
    if rel.starts_with('/') || base.is_empty() {
        rel.to_string()
    } else if base.ends_with('/') {
        format!("{base}{rel}")
    } else {
        format!("{base}/{rel}")
    }
}

// ── Bounded ZIP reader (stored + deflate + CRC32) ─────────

struct ZipEntry {
    name: String,
    compression_method: u16,
    crc32: u32,
    compressed_size: u64,
    uncompressed_size: u64,
    local_header_offset: u64,
}

fn read_u16_le(buf: &[u8], off: usize) -> Result<u16, String> {
    let slice = buf
        .get(off..off + 2)
        .ok_or_else(|| "truncated zip archive".to_string())?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32_le(buf: &[u8], off: usize) -> Result<u32, String> {
    let slice = buf
        .get(off..off + 4)
        .ok_or_else(|| "truncated zip archive".to_string())?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_u64_le(buf: &[u8], off: usize) -> Result<u64, String> {
    let slice = buf
        .get(off..off + 8)
        .ok_or_else(|| "truncated zip archive".to_string())?;
    Ok(u64::from_le_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]))
}

fn parse_zip_directory(data: &[u8]) -> Result<Vec<ZipEntry>, String> {
    if data.len() < 22 {
        return Err("File is not a zip file".to_string());
    }
    let min_off = data.len().saturating_sub(22 + 65535);
    let mut eocd_off = None;
    for pos in (min_off..=data.len() - 22).rev() {
        if &data[pos..pos + 4] == b"PK\x05\x06" {
            let comment_len = read_u16_le(data, pos + 20)? as usize;
            if pos + 22 + comment_len == data.len() {
                eocd_off = Some(pos);
                break;
            }
        }
    }
    let eocd = eocd_off.ok_or_else(|| "File is not a zip file".to_string())?;
    let mut total_entries = read_u16_le(data, eocd + 10)? as u64;
    let mut cd_size = read_u32_le(data, eocd + 12)? as u64;
    let mut cd_offset = read_u32_le(data, eocd + 16)? as u64;

    if (total_entries == 0xFFFF || cd_size == 0xFFFFFFFF || cd_offset == 0xFFFFFFFF)
        && eocd >= 20
        && &data[eocd - 20..eocd - 16] == b"PK\x06\x07"
    {
        let z64_off = read_u64_le(data, eocd - 12)? as usize;
        if z64_off + 56 <= data.len() && &data[z64_off..z64_off + 4] == b"PK\x06\x06" {
            total_entries = read_u64_le(data, z64_off + 32)?;
            cd_size = read_u64_le(data, z64_off + 40)?;
            cd_offset = read_u64_le(data, z64_off + 48)?;
        }
    }

    if total_entries as usize > MAX_PARTS {
        return Err("package part count exceeds limit".to_string());
    }
    let cd_start = cd_offset as usize;
    let cd_end = cd_start
        .checked_add(cd_size as usize)
        .ok_or_else(|| "invalid zip central directory".to_string())?;
    if cd_end > data.len() {
        return Err("invalid zip central directory".to_string());
    }

    let mut entries = Vec::with_capacity(total_entries as usize);
    let mut pos = cd_start;
    for _ in 0..total_entries {
        if pos + 46 > cd_end || &data[pos..pos + 4] != b"PK\x01\x02" {
            return Err("corrupt zip central directory header".to_string());
        }
        let flags = read_u16_le(data, pos + 8)?;
        let method = read_u16_le(data, pos + 10)?;
        let crc32 = read_u32_le(data, pos + 16)?;
        let mut comp_size = read_u32_le(data, pos + 20)? as u64;
        let mut uncomp_size = read_u32_le(data, pos + 24)? as u64;
        let name_len = read_u16_le(data, pos + 28)? as usize;
        let extra_len = read_u16_le(data, pos + 30)? as usize;
        let comment_len = read_u16_le(data, pos + 32)? as usize;
        let mut local_off = read_u32_le(data, pos + 42)? as u64;

        let name_start = pos + 46;
        let name_end = name_start + name_len;
        let extra_end = name_end + extra_len;
        let next_pos = extra_end + comment_len;
        if next_pos > cd_end {
            return Err("corrupt zip entry lengths".to_string());
        }
        let name_bytes = &data[name_start..name_end];
        let name = if flags & 0x0800 != 0 {
            String::from_utf8(name_bytes.to_vec())
                .map_err(|_| "invalid UTF-8 zip entry name".to_string())?
        } else {
            // CP437 / ASCII fallback
            String::from_utf8_lossy(name_bytes).into_owned()
        };

        // Parse ZIP64 extra field (header id 0x0001) if needed.
        if comp_size == 0xFFFFFFFF || uncomp_size == 0xFFFFFFFF || local_off == 0xFFFFFFFF {
            let mut ep = name_end;
            while ep + 4 <= extra_end {
                let hid = read_u16_le(data, ep)?;
                let hsz = read_u16_le(data, ep + 2)? as usize;
                let fstart = ep + 4;
                let fend = fstart + hsz;
                if fend > extra_end {
                    break;
                }
                if hid == 0x0001 {
                    let mut p = fstart;
                    if uncomp_size == 0xFFFFFFFF && p + 8 <= fend {
                        uncomp_size = read_u64_le(data, p)?;
                        p += 8;
                    }
                    if comp_size == 0xFFFFFFFF && p + 8 <= fend {
                        comp_size = read_u64_le(data, p)?;
                        p += 8;
                    }
                    if local_off == 0xFFFFFFFF && p + 8 <= fend {
                        local_off = read_u64_le(data, p)?;
                    }
                    break;
                }
                ep = fend;
            }
        }

        entries.push(ZipEntry {
            name,
            compression_method: method,
            crc32,
            compressed_size: comp_size,
            uncompressed_size: uncomp_size,
            local_header_offset: local_off,
        });
        pos = next_pos;
    }
    Ok(entries)
}

fn read_zip_entry(data: &[u8], entry: &ZipEntry, cap: u64) -> Result<Vec<u8>, String> {
    let lo = entry.local_header_offset as usize;
    if lo + 30 > data.len() || &data[lo..lo + 4] != b"PK\x03\x04" {
        return Err(format!("corrupt local header: {}", entry.name));
    }
    let name_len = read_u16_le(data, lo + 26)? as usize;
    let extra_len = read_u16_le(data, lo + 28)? as usize;
    let payload_start = lo + 30 + name_len + extra_len;
    let payload_end = payload_start
        .checked_add(entry.compressed_size as usize)
        .ok_or_else(|| format!("corrupt payload bounds: {}", entry.name))?;
    if payload_end > data.len() {
        return Err(format!("truncated payload: {}", entry.name));
    }
    let raw = &data[payload_start..payload_end];

    let unpacked = match entry.compression_method {
        0 => {
            if raw.len() as u64 > cap {
                return Err(format!("package part exceeds byte limit: {}", entry.name));
            }
            raw.to_vec()
        }
        8 => {
            let mut decoder = DeflateDecoder::new(raw).take(cap + 1);
            let mut buf = Vec::new();
            decoder
                .read_to_end(&mut buf)
                .map_err(|e| format!("deflate error in {}: {e}", entry.name))?;
            if buf.len() as u64 > cap {
                return Err(format!("package part exceeds byte limit: {}", entry.name));
            }
            buf
        }
        other => {
            return Err(format!(
                "unsupported zip compression {other} in {}",
                entry.name
            ))
        }
    };

    if unpacked.len() as u64 != entry.uncompressed_size {
        return Err(format!("CRC failed: {}", entry.name));
    }
    let actual_crc = crc32fast::hash(&unpacked);
    if actual_crc != entry.crc32 {
        return Err(format!("CRC failed: {}", entry.name));
    }
    Ok(unpacked)
}

// ── Strict defused namespace-aware XML DOM parser ─────────

#[derive(Debug)]
struct XmlNode {
    tag: String,
    attrs: Vec<(String, String)>,
    children: Vec<XmlNode>,
}

impl XmlNode {
    fn get_attr(&self, key: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    fn find_direct(&self, tag: &str) -> Option<&XmlNode> {
        self.children.iter().find(|c| c.tag == tag)
    }

    fn findall_direct(&self, tag: &str) -> Vec<&XmlNode> {
        self.children.iter().filter(|c| c.tag == tag).collect()
    }

    fn findall_path<'a>(&'a self, path: &[&str]) -> Vec<&'a XmlNode> {
        let mut cur = vec![self];
        for seg in path {
            let mut next = Vec::new();
            for node in cur {
                for child in &node.children {
                    if child.tag == *seg {
                        next.push(child);
                    }
                }
            }
            cur = next;
        }
        cur
    }

    fn iter_all<'a>(&'a self, out: &mut Vec<&'a XmlNode>) {
        out.push(self);
        for child in &self.children {
            child.iter_all(out);
        }
    }

    fn iter_tag<'a>(&'a self, tag: &str, out: &mut Vec<&'a XmlNode>) {
        if self.tag == tag {
            out.push(self);
        }
        for child in &self.children {
            child.iter_tag(tag, out);
        }
    }

    fn has_descendant_tag(&self, tag: &str) -> bool {
        for child in &self.children {
            if child.tag == tag || child.has_descendant_tag(tag) {
                return true;
            }
        }
        false
    }

    fn count_parent_child(&self, parent_tag: &str, child_tag: &str) -> usize {
        let mut count = 0;
        if self.tag == parent_tag {
            count += self.children.iter().filter(|c| c.tag == child_tag).count();
        }
        for child in &self.children {
            count += child.count_parent_child(parent_tag, child_tag);
        }
        count
    }
}

fn xml_unescape_strict(s: &str) -> Result<String, String> {
    if !s.contains('&') {
        return Ok(s.to_string());
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        let semi = after
            .find(';')
            .ok_or_else(|| "unterminated XML entity reference".to_string())?;
        let ent = &after[..semi];
        match ent {
            "amp" => out.push('&'),
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "quot" => out.push('"'),
            "apos" => out.push('\''),
            _ if ent.starts_with("#x") || ent.starts_with("#X") => {
                let code = u32::from_str_radix(&ent[2..], 16)
                    .map_err(|_| format!("invalid hex char ref &{ent};"))?;
                let ch = char::from_u32(code)
                    .ok_or_else(|| format!("invalid Unicode scalar &{ent};"))?;
                out.push(ch);
            }
            _ if ent.starts_with('#') => {
                let code = ent[1..]
                    .parse::<u32>()
                    .map_err(|_| format!("invalid decimal char ref &{ent};"))?;
                let ch = char::from_u32(code)
                    .ok_or_else(|| format!("invalid Unicode scalar &{ent};"))?;
                out.push(ch);
            }
            _ => return Err(format!("forbidden or unknown XML entity &{ent};")),
        }
        rest = &after[semi + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

fn is_xml_name_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':') || b >= 0x80
}

fn resolve_qname(
    raw: &str,
    ns_stack: &[HashMap<String, String>],
    is_attr: bool,
) -> Result<String, String> {
    if let Some((prefix, local)) = raw.split_once(':') {
        if prefix.is_empty() || local.is_empty() || local.contains(':') {
            return Err(format!("invalid QName: {raw}"));
        }
        if prefix == "xml" {
            return Ok(format!("{{http://www.w3.org/XML/1998/namespace}}{local}"));
        }
        for scope in ns_stack.iter().rev() {
            if let Some(uri) = scope.get(prefix) {
                return Ok(if uri.is_empty() {
                    local.to_string()
                } else {
                    format!("{{{uri}}}{local}")
                });
            }
        }
        Err(format!("unbound XML prefix: {prefix}"))
    } else if is_attr {
        Ok(raw.to_string())
    } else {
        for scope in ns_stack.iter().rev() {
            if let Some(uri) = scope.get("") {
                return Ok(if uri.is_empty() {
                    raw.to_string()
                } else {
                    format!("{{{uri}}}{raw}")
                });
            }
        }
        Ok(raw.to_string())
    }
}

fn parse_xml_strict(raw_bytes: &[u8]) -> Result<XmlNode, String> {
    let text = std::str::from_utf8(raw_bytes)
        .map_err(|e| format!("invalid UTF-8 XML: {e}"))?
        .strip_prefix('\u{feff}')
        .unwrap_or_else(|| std::str::from_utf8(raw_bytes).unwrap());
    let bytes = text.as_bytes();
    let n = bytes.len();
    let mut i = 0usize;
    let mut stack: Vec<(String, XmlNode, HashMap<String, String>)> = Vec::new();
    let mut ns_stack: Vec<HashMap<String, String>> = Vec::new();
    let mut root: Option<XmlNode> = None;

    let skip_ws = |idx: &mut usize| {
        while *idx < n && matches!(bytes[*idx], b' ' | b'\t' | b'\r' | b'\n') {
            *idx += 1;
        }
    };

    while i < n {
        if bytes[i] != b'<' {
            let start = i;
            while i < n && bytes[i] != b'<' {
                i += 1;
            }
            let chunk = &text[start..i];
            if stack.is_empty() {
                if !chunk.trim().is_empty() {
                    return Err("unexpected character data outside root element".to_string());
                }
            } else {
                // Validate entities in text content
                let _ = xml_unescape_strict(chunk)?;
            }
            continue;
        }
        // Comments <!-- ... -->
        if text[i..].starts_with("<!--") {
            let end = text[i + 4..]
                .find("-->")
                .ok_or_else(|| "unclosed XML comment".to_string())?;
            i = i + 4 + end + 3;
            continue;
        }
        // Processing instruction <? ... ?>
        if text[i..].starts_with("<?") {
            let end = text[i + 2..]
                .find("?>")
                .ok_or_else(|| "unclosed XML processing instruction".to_string())?;
            i = i + 2 + end + 2;
            continue;
        }
        // CDATA <![CDATA[ ... ]]>
        if text[i..].starts_with("<![CDATA[") {
            if stack.is_empty() {
                return Err("CDATA outside root element".to_string());
            }
            let end = text[i + 9..]
                .find("]]>")
                .ok_or_else(|| "unclosed CDATA".to_string())?;
            i = i + 9 + end + 3;
            continue;
        }
        // Reject DTD / ENTITY declarations (defusedxml behavior)
        if text[i..].starts_with("<!") {
            return Err("DTD/entity declarations are forbidden in OOXML".to_string());
        }
        // End tag </name>
        if i + 1 < n && bytes[i + 1] == b'/' {
            i += 2;
            let name_start = i;
            while i < n && is_xml_name_char(bytes[i]) {
                i += 1;
            }
            if i == name_start {
                return Err("empty XML closing tag".to_string());
            }
            let raw_name = &text[name_start..i];
            skip_ws(&mut i);
            if i >= n || bytes[i] != b'>' {
                return Err("malformed XML closing tag".to_string());
            }
            i += 1;
            let (open_raw, node, _scope) = stack
                .pop()
                .ok_or_else(|| format!("unexpected closing tag </{raw_name}>"))?;
            ns_stack.pop();
            if open_raw != raw_name {
                return Err(format!(
                    "mismatched XML tags: <{open_raw}> vs </{raw_name}>"
                ));
            }
            if let Some(parent) = stack.last_mut() {
                parent.1.children.push(node);
            } else {
                root = Some(node);
            }
            continue;
        }
        // Start tag <name attrs... [/]>
        if stack.is_empty() && root.is_some() {
            return Err("multiple root elements in XML".to_string());
        }
        i += 1;
        let name_start = i;
        while i < n && is_xml_name_char(bytes[i]) {
            i += 1;
        }
        if i == name_start {
            return Err("malformed XML start tag".to_string());
        }
        let raw_tag = text[name_start..i].to_string();
        let mut raw_attrs: Vec<(String, String)> = Vec::new();
        let mut seen_raw_attrs: HashSet<String> = HashSet::new();
        let mut self_closing = false;

        loop {
            skip_ws(&mut i);
            if i >= n {
                return Err("unclosed XML start tag".to_string());
            }
            if bytes[i] == b'>' {
                i += 1;
                break;
            }
            if bytes[i] == b'/' {
                if i + 1 < n && bytes[i + 1] == b'>' {
                    self_closing = true;
                    i += 2;
                    break;
                }
                return Err("malformed self-closing XML tag".to_string());
            }
            let astart = i;
            while i < n && is_xml_name_char(bytes[i]) {
                i += 1;
            }
            if i == astart {
                return Err("invalid XML attribute name".to_string());
            }
            let aname = text[astart..i].to_string();
            if !seen_raw_attrs.insert(aname.clone()) {
                return Err(format!("duplicate XML attribute: {aname}"));
            }
            skip_ws(&mut i);
            if i >= n || bytes[i] != b'=' {
                return Err(format!("expected '=' after attribute {aname}"));
            }
            i += 1;
            skip_ws(&mut i);
            if i >= n || (bytes[i] != b'"' && bytes[i] != b'\'') {
                return Err(format!("expected quoted value for attribute {aname}"));
            }
            let quote = bytes[i];
            i += 1;
            let vstart = i;
            while i < n && bytes[i] != quote {
                if bytes[i] == b'<' {
                    return Err("unescaped '<' in XML attribute value".to_string());
                }
                i += 1;
            }
            if i >= n {
                return Err("unterminated XML attribute value".to_string());
            }
            let aval = xml_unescape_strict(&text[vstart..i])?;
            i += 1;
            raw_attrs.push((aname, aval));
        }

        let mut scope: HashMap<String, String> = HashMap::new();
        for (k, v) in &raw_attrs {
            if k == "xmlns" {
                scope.insert(String::new(), v.clone());
            } else if let Some(prefix) = k.strip_prefix("xmlns:") {
                scope.insert(prefix.to_string(), v.clone());
            }
        }
        ns_stack.push(scope.clone());
        let resolved_tag = resolve_qname(&raw_tag, &ns_stack, false)?;
        let mut attrs = Vec::new();
        for (k, v) in raw_attrs {
            if k == "xmlns" || k.starts_with("xmlns:") {
                continue;
            }
            let rk = resolve_qname(&k, &ns_stack, true)?;
            attrs.push((rk, v));
        }
        let node = XmlNode {
            tag: resolved_tag,
            attrs,
            children: Vec::new(),
        };
        if self_closing {
            ns_stack.pop();
            if let Some(parent) = stack.last_mut() {
                parent.1.children.push(node);
            } else {
                root = Some(node);
            }
        } else {
            stack.push((raw_tag, node, scope));
        }
    }

    if !stack.is_empty() {
        return Err("unclosed XML element(s)".to_string());
    }
    root.ok_or_else(|| "empty XML document".to_string())
}

// ── PPTX Package QA ───────────────────────────────────────

pub fn inspect_pptx_package(path: &str, expected_pages: Option<usize>) -> Value {
    let mut result = json!({
        "ok": false,
        "bytes": 0,
        "slides": 0,
        "parts": 0,
        "editableTextBoxes": 0,
        "nativeTables": 0,
        "nativeCharts": 0,
        "animationSteps": 0,
        "findings": [],
    });

    let check = (|| -> Result<(), String> {
        let meta = std::fs::metadata(path).map_err(|e| e.to_string())?;
        let file_bytes = meta.len();
        result["bytes"] = json!(file_bytes);
        if file_bytes == 0 || file_bytes > MAX_PACKAGE_BYTES {
            return Err("package byte limit exceeded or empty".to_string());
        }
        let archive_bytes = std::fs::read(path).map_err(|e| e.to_string())?;
        let entries = parse_zip_directory(&archive_bytes)?;
        if entries.len() > MAX_PARTS {
            return Err("package part count exceeds limit".to_string());
        }
        let mut names: HashSet<String> = HashSet::with_capacity(entries.len());
        for entry in &entries {
            if !names.insert(entry.name.clone()) {
                return Err("package contains duplicate part names".to_string());
            }
        }
        let mut unpacked: u64 = 0;
        let mut xml_bytes: u64 = 0;
        for entry in &entries {
            let name = &entry.name;
            if name.starts_with('/')
                || name.contains('\\')
                || posix_normpath(name) != *name
                || name.starts_with("../")
            {
                return Err(format!("unsafe package part: {name}"));
            }
            let is_xml = name.ends_with(".xml") || name.ends_with(".rels");
            let cap = if is_xml {
                MAX_XML_BYTES
            } else {
                MAX_PART_BYTES
            };
            if is_xml {
                xml_bytes = xml_bytes.saturating_add(entry.uncompressed_size);
                if xml_bytes > MAX_TOTAL_XML_BYTES {
                    return Err("package XML exceeds aggregate byte limit".to_string());
                }
            }
            if entry.uncompressed_size > cap {
                return Err(format!("package part exceeds byte limit: {name}"));
            }
            unpacked = unpacked.saturating_add(entry.uncompressed_size);
            if unpacked > MAX_UNPACKED_BYTES {
                return Err("unpacked package exceeds byte limit".to_string());
            }
        }
        result["parts"] = json!(entries.len());

        for required in [
            "[Content_Types].xml",
            "_rels/.rels",
            "ppt/presentation.xml",
            "ppt/_rels/presentation.xml.rels",
        ] {
            if !names.contains(required) {
                return Err(format!("missing package part: {required}"));
            }
        }

        // Verify every part's CRC32 (archive.testzip()) and parse XML/rels.
        let mut documents: HashMap<String, XmlNode> = HashMap::new();
        for entry in &entries {
            let is_xml = entry.name.ends_with(".xml") || entry.name.ends_with(".rels");
            let cap = if is_xml {
                MAX_XML_BYTES
            } else {
                MAX_PART_BYTES
            };
            let content = read_zip_entry(&archive_bytes, entry, cap)?;
            if is_xml {
                let doc = parse_xml_strict(&content)?;
                documents.insert(entry.name.clone(), doc);
            }
        }

        let ct_doc = &documents["[Content_Types].xml"];
        let ct_default_tag = clark(NS_CT, "Default");
        let ct_override_tag = clark(NS_CT, "Override");
        let mut defaults: HashSet<String> = HashSet::new();
        let mut overrides: HashSet<String> = HashSet::new();
        for child in &ct_doc.children {
            if child.tag == ct_default_tag {
                if let Some(ext) = child.get_attr("Extension") {
                    defaults.insert(ext.to_string());
                }
            } else if child.tag == ct_override_tag {
                let pn = child
                    .get_attr("PartName")
                    .unwrap_or("")
                    .trim_start_matches('/');
                overrides.insert(pn.to_string());
            }
        }
        for name in &names {
            if name == "[Content_Types].xml" {
                continue;
            }
            let ext = name.rsplit('.').next().unwrap_or("");
            if !overrides.contains(name) && !defaults.contains(ext) {
                return Err(format!("part has no declared content type: {name}"));
            }
        }
        for name in &overrides {
            if !names.contains(name) {
                return Err(format!("content type points to missing part: {name}"));
            }
        }

        let rel_tag = clark(NS_REL, "Relationship");
        let mut relationships: HashMap<String, HashMap<String, (String, bool)>> = HashMap::new();
        for (name, doc) in &documents {
            if !name.ends_with(".rels") {
                continue;
            }
            let (base, source) = if name == "_rels/.rels" {
                (String::new(), String::new())
            } else {
                let (directory, filename) = posix_split(name);
                let (_, dir_base) = posix_split(directory);
                if dir_base != "_rels" {
                    return Err(format!("invalid relationship part: {name}"));
                }
                let (parent_dir, _) = posix_split(directory);
                let src = posix_join(parent_dir, &filename[..filename.len() - 5]);
                if !names.contains(&src) {
                    return Err(format!("relationship source missing: {src}"));
                }
                (parent_dir.to_string(), src)
            };
            let mut links: HashMap<String, (String, bool)> = HashMap::new();
            for rel in doc.findall_direct(&rel_tag) {
                let id = rel.get_attr("Id").unwrap_or("");
                let target = rel.get_attr("Target").unwrap_or("");
                if id.is_empty() || target.is_empty() || links.contains_key(id) {
                    return Err(format!("invalid or duplicate relationship: {name}"));
                }
                let external = rel.get_attr("TargetMode") == Some("External");
                let resolved = if external {
                    target.to_string()
                } else if let Some(stripped) = target.strip_prefix('/') {
                    posix_normpath(stripped)
                } else {
                    posix_normpath(&posix_join(&base, target))
                };
                if !external && !names.contains(&resolved) {
                    return Err(format!("{name}: missing relationship target {resolved}"));
                }
                links.insert(id.to_string(), (resolved, external));
            }
            relationships.insert(source, links);
        }

        let r_prefix = format!("{{{NS_R}}}");
        let empty_links: HashMap<String, (String, bool)> = HashMap::new();
        for (name, doc) in &documents {
            if name.ends_with(".rels") {
                continue;
            }
            let links = relationships.get(name).unwrap_or(&empty_links);
            let mut all_nodes = Vec::new();
            doc.iter_all(&mut all_nodes);
            for el in all_nodes {
                for (k, v) in &el.attrs {
                    if k.starts_with(&r_prefix) && !links.contains_key(v) {
                        return Err(format!("{name}: unresolved relationship {v}"));
                    }
                }
            }
        }

        let pres = &documents["ppt/presentation.xml"];
        let sld_id_lst_tag = clark(NS_P, "sldIdLst");
        let sld_id_tag = clark(NS_P, "sldId");
        let r_id_attr = clark(NS_R, "id");
        let p_sld_tag = clark(NS_P, "sld");
        let pres_links = relationships
            .get("ppt/presentation.xml")
            .ok_or_else(|| "missing presentation relationships".to_string())?;

        let slide_ids = pres.findall_path(&[&sld_id_lst_tag, &sld_id_tag]);
        let mut ordered: Vec<String> = Vec::new();
        let mut ids: HashSet<String> = HashSet::new();
        for slide in slide_ids {
            let identity = slide.get_attr("id").unwrap_or("");
            if identity.is_empty() || !ids.insert(identity.to_string()) {
                return Err("duplicate or absent presentation slide id".to_string());
            }
            let rid = slide
                .get_attr(&r_id_attr)
                .ok_or_else(|| "missing slide relationship id".to_string())?;
            let (target, external) = pres_links
                .get(rid)
                .ok_or_else(|| format!("unresolved slide relationship {rid}"))?;
            if *external
                || !documents
                    .get(target)
                    .is_some_and(|doc| doc.tag == p_sld_tag)
            {
                return Err("presentation slide relationship is not a slide".to_string());
            }
            ordered.push(target.clone());
        }
        let unique_ordered: HashSet<&String> = ordered.iter().collect();
        if ordered.is_empty() || unique_ordered.len() != ordered.len() {
            return Err("presentation has no slides or duplicate slide references".to_string());
        }
        if let Some(exp) = expected_pages {
            if ordered.len() != exp {
                return Err(format!("expected {exp} slides, found {}", ordered.len()));
            }
        }
        result["slides"] = json!(ordered.len());

        let p_cnvpr = clark(NS_P, "cNvPr");
        let p_transition = clark(NS_P, "transition");
        let mc_alt = clark(NS_MC, "AlternateContent");
        let p_sptgt = clark(NS_P, "spTgt");
        let p_bldp = clark(NS_P, "bldP");
        let p_timing = clark(NS_P, "timing");
        let p_tnlst = clark(NS_P, "tnLst");
        let p_par = clark(NS_P, "par");
        let p_ctn = clark(NS_P, "cTn");
        let p_childtnlst = clark(NS_P, "childTnLst");
        let p_seq = clark(NS_P, "seq");
        let p_csld = clark(NS_P, "cSld");
        let p_clrmapovr = clark(NS_P, "clrMapOvr");
        let p_extlst = clark(NS_P, "extLst");
        let a_norm_autofit = clark(NS_A, "normAutofit");
        let p_sp = clark(NS_P, "sp");
        let p_txbody = clark(NS_P, "txBody");
        let a_tbl = clark(NS_A, "tbl");
        let c_chart = clark(NS_C, "chart");

        let allowed_order = [&p_csld, &p_clrmapovr, &p_transition, &p_timing, &p_extlst];
        let mut editable_text_boxes = 0usize;
        let mut native_tables = 0usize;
        let mut native_charts = 0usize;
        let mut animation_steps = 0usize;

        for name in &ordered {
            let root = &documents[name];
            let mut cnvprs = Vec::new();
            root.iter_tag(&p_cnvpr, &mut cnvprs);
            let mut present: HashSet<String> = HashSet::new();
            for node in cnvprs {
                let Some(id) = node.get_attr("id") else {
                    return Err(format!("{name}: duplicate or absent shape id"));
                };
                if !present.insert(id.to_string()) {
                    return Err(format!("{name}: duplicate or absent shape id"));
                }
            }
            let order: Vec<&str> = root
                .children
                .iter()
                .map(|child| {
                    if child.tag == mc_alt && child.has_descendant_tag(&p_transition) {
                        p_transition.as_str()
                    } else {
                        child.tag.as_str()
                    }
                })
                .collect();
            if order
                .iter()
                .filter(|&&t| t == p_transition.as_str())
                .count()
                > 1
            {
                return Err(format!("{name}: more than one slide transition"));
            }
            let mut sptgts = Vec::new();
            root.iter_tag(&p_sptgt, &mut sptgts);
            for target in sptgts {
                let spid = target.get_attr("spid");
                if !spid.is_some_and(|s| present.contains(s)) {
                    return Err(format!(
                        "{name}: animation targets missing shape {}",
                        spid.unwrap_or("None")
                    ));
                }
            }
            let mut bldps = Vec::new();
            root.iter_tag(&p_bldp, &mut bldps);
            for build in bldps {
                let spid = build.get_attr("spid");
                if !spid.is_some_and(|s| present.contains(s)) {
                    return Err(format!(
                        "{name}: build list names missing shape {}",
                        spid.unwrap_or("None")
                    ));
                }
            }
            animation_steps += root
                .findall_path(&[
                    &p_timing,
                    &p_tnlst,
                    &p_par,
                    &p_ctn,
                    &p_childtnlst,
                    &p_seq,
                    &p_ctn,
                    &p_childtnlst,
                    &p_par,
                ])
                .len();

            let ranks: Vec<usize> = order
                .iter()
                .filter_map(|tag| allowed_order.iter().position(|a| a.as_str() == *tag))
                .collect();
            let mut unique_sorted_ranks: Vec<usize> = ranks
                .iter()
                .copied()
                .collect::<HashSet<_>>()
                .into_iter()
                .collect();
            unique_sorted_ranks.sort_unstable();
            if order.is_empty() || order[0] != p_csld.as_str() || ranks != unique_sorted_ranks {
                return Err(format!("{name}: invalid slide child order"));
            }

            let mut fits = Vec::new();
            root.iter_tag(&a_norm_autofit, &mut fits);
            for fit in fits {
                if fit.get_attr("fontScale").is_none() {
                    return Err(format!(
                        "{name}: bare normAutofit (PowerPoint/WPS open it at 100%, LibreOffice refits it); write the fitted fontScale or noAutofit"
                    ));
                }
            }

            editable_text_boxes += root.count_parent_child(&p_sp, &p_txbody);
            let mut tbls = Vec::new();
            root.iter_tag(&a_tbl, &mut tbls);
            native_tables += tbls.len();
            let mut charts = Vec::new();
            root.iter_tag(&c_chart, &mut charts);
            native_charts += charts.len();
        }

        result["editableTextBoxes"] = json!(editable_text_boxes);
        result["nativeTables"] = json!(native_tables);
        result["nativeCharts"] = json!(native_charts);
        result["animationSteps"] = json!(animation_steps);

        let c_chart_space = clark(NS_C, "chartSpace");
        let c_plot_area = clark(NS_C, "plotArea");
        let c_ax_id = clark(NS_C, "axId");
        let c_cross_ax = clark(NS_C, "crossAx");
        let axis_tags = [
            clark(NS_C, "catAx"),
            clark(NS_C, "valAx"),
            clark(NS_C, "dateAx"),
            clark(NS_C, "serAx"),
        ];

        for (name, doc) in &documents {
            if doc.tag != c_chart_space {
                continue;
            }
            let mut plots = Vec::new();
            doc.iter_tag(&c_plot_area, &mut plots);
            for plot in plots {
                let mut axes: HashSet<String> = HashSet::new();
                for child in &plot.children {
                    if axis_tags.contains(&child.tag) {
                        if let Some(ax_node) = child.find_direct(&c_ax_id) {
                            if let Some(v) = ax_node.get_attr("val") {
                                axes.insert(v.to_string());
                            }
                        }
                    }
                }
                for child in &plot.children {
                    for axis in child.findall_direct(&c_ax_id) {
                        let val = axis.get_attr("val");
                        if !val.is_some_and(|v| axes.contains(v)) {
                            return Err(format!(
                                "{name}: chart references undeclared axis {}",
                                val.unwrap_or("None")
                            ));
                        }
                    }
                    for cross in child.findall_direct(&c_cross_ax) {
                        let val = cross.get_attr("val");
                        if !val.is_some_and(|v| axes.contains(v)) {
                            return Err(format!("{name}: chart references missing cross axis"));
                        }
                    }
                }
            }
        }
        result["ok"] = json!(true);
        Ok(())
    })();

    if let Err(err) = check {
        let msg: String = err.chars().take(1000).collect();
        result["findings"] = json!([msg]);
    }
    result
}
