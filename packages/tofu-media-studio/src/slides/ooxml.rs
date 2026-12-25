//! Shared pure-Rust OOXML / ZIP / strict-XML / image-header primitives.
//!
//! Zero `unsafe`, bounded ZIP decompression + creation (`flate2` + `crc32fast`),
//! strict non-entity-expanding namespace-aware XML DOM parser (DTD/ENTITY forbidden),
//! and atomic filesystem helpers.

use flate2::read::DeflateDecoder;
use flate2::write::DeflateEncoder;
use flate2::Compression;
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::path::Path;

pub const NS_P: &str = "http://schemas.openxmlformats.org/presentationml/2006/main";
pub const NS_A: &str = "http://schemas.openxmlformats.org/drawingml/2006/main";
pub const NS_C: &str = "http://schemas.openxmlformats.org/drawingml/2006/chart";
pub const NS_R: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
pub const NS_REL: &str = "http://schemas.openxmlformats.org/package/2006/relationships";
pub const NS_CT: &str = "http://schemas.openxmlformats.org/package/2006/content-types";
pub const NS_MC: &str = "http://schemas.openxmlformats.org/markup-compatibility/2006";

pub const MAX_PARTS: usize = 10_000;
/// DrawingML stores 100% as 100,000 thousandths of a percent.
pub(super) const OOXML_FULL_SCALE: i64 = 100_000;

pub fn clark(ns: &str, local: &str) -> String {
    format!("{{{ns}}}{local}")
}

pub fn local_name(tag: &str) -> &str {
    match tag.rfind('}') {
        Some(idx) => &tag[idx + 1..],
        None => tag,
    }
}

pub use tofu_bytes_util::posix_normpath;

pub fn posix_split(path: &str) -> (&str, &str) {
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

pub fn posix_join(base: &str, rel: &str) -> String {
    if rel.starts_with('/') || base.is_empty() {
        rel.to_string()
    } else if base.ends_with('/') {
        format!("{base}{rel}")
    } else {
        format!("{base}/{rel}")
    }
}

pub fn resolve_rel_target(base_dir: &str, target: &str) -> String {
    if let Some(stripped) = target.strip_prefix('/') {
        posix_normpath(stripped)
    } else {
        posix_normpath(&posix_join(base_dir, target))
    }
}

pub fn rels_part_for(part_name: &str) -> String {
    let (dir, file) = posix_split(part_name);
    if dir.is_empty() {
        format!("_rels/{file}.rels")
    } else {
        format!("{dir}/_rels/{file}.rels")
    }
}

// ── XML & HTML escaping ───────────────────────────────────

pub fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            // Strip illegal XML 1.0 control characters (keep tab, LF, CR)
            c if (c as u32) < 0x20 && !matches!(c, '\t' | '\n' | '\r') => {}
            c => out.push(c),
        }
    }
    out
}

pub fn html_escape_no_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            c => out.push(c),
        }
    }
    out
}

pub fn html_escape_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            c => out.push(c),
        }
    }
    out
}

// ── Bounded ZIP reader (stored + deflate + CRC32) ─────────

#[derive(Debug, Clone)]
pub struct ZipEntry {
    pub name: String,
    pub compression_method: u16,
    pub crc32: u32,
    pub compressed_size: u64,
    pub uncompressed_size: u64,
    pub local_header_offset: u64,
    pub external_attr: u32,
}

impl ZipEntry {
    pub fn is_dir(&self) -> bool {
        self.name.ends_with('/')
    }

    pub fn unix_mode(&self) -> u16 {
        ((self.external_attr >> 16) & 0xFFFF) as u16
    }
}

fn read_u16_le(buf: &[u8], off: usize) -> Result<u16, String> {
    let end = off
        .checked_add(2)
        .ok_or_else(|| "truncated zip archive".to_string())?;
    let slice = buf
        .get(off..end)
        .ok_or_else(|| "truncated zip archive".to_string())?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32_le(buf: &[u8], off: usize) -> Result<u32, String> {
    let end = off
        .checked_add(4)
        .ok_or_else(|| "truncated zip archive".to_string())?;
    let slice = buf
        .get(off..end)
        .ok_or_else(|| "truncated zip archive".to_string())?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_u64_le(buf: &[u8], off: usize) -> Result<u64, String> {
    let end = off
        .checked_add(8)
        .ok_or_else(|| "truncated zip archive".to_string())?;
    let slice = buf
        .get(off..end)
        .ok_or_else(|| "truncated zip archive".to_string())?;
    Ok(u64::from_le_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]))
}

pub fn parse_zip_directory(data: &[u8]) -> Result<Vec<ZipEntry>, String> {
    if data.len() < 22 {
        return Err("File is not a zip file".to_string());
    }
    let min_off = data.len().saturating_sub(22 + 65535);
    let mut eocd_off = None;
    for pos in (min_off..=data.len() - 22).rev() {
        if &data[pos..pos + 4] == b"PK\x05\x06" {
            let comment_len = read_u16_le(data, pos + 20)? as usize;
            if pos.checked_add(22).and_then(|v| v.checked_add(comment_len)) == Some(data.len()) {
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
        let z64_off_u64 = read_u64_le(data, eocd - 12)?;
        if let Ok(z64_off) = usize::try_from(z64_off_u64) {
            if z64_off.checked_add(56).is_some_and(|end| end <= data.len())
                && &data[z64_off..z64_off + 4] == b"PK\x06\x06"
            {
                total_entries = read_u64_le(data, z64_off + 32)?;
                cd_size = read_u64_le(data, z64_off + 40)?;
                cd_offset = read_u64_le(data, z64_off + 48)?;
            }
        }
    }

    let total_entries_usize = usize::try_from(total_entries)
        .map_err(|_| "package part count exceeds limit".to_string())?;
    if total_entries_usize > MAX_PARTS {
        return Err("package part count exceeds limit".to_string());
    }
    let cd_start =
        usize::try_from(cd_offset).map_err(|_| "invalid zip central directory".to_string())?;
    let cd_size_usize =
        usize::try_from(cd_size).map_err(|_| "invalid zip central directory".to_string())?;
    let cd_end = cd_start
        .checked_add(cd_size_usize)
        .ok_or_else(|| "invalid zip central directory".to_string())?;
    if cd_end > data.len() {
        return Err("invalid zip central directory".to_string());
    }

    let mut entries = Vec::with_capacity(total_entries_usize);
    let mut pos = cd_start;
    for _ in 0..total_entries_usize {
        if pos.checked_add(46).is_none_or(|end| end > cd_end)
            || &data[pos..pos + 4] != b"PK\x01\x02"
        {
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
        let external_attr = read_u32_le(data, pos + 38)?;
        let mut local_off = read_u32_le(data, pos + 42)? as u64;

        let name_start = pos
            .checked_add(46)
            .ok_or_else(|| "corrupt zip entry lengths".to_string())?;
        let name_end = name_start
            .checked_add(name_len)
            .ok_or_else(|| "corrupt zip entry lengths".to_string())?;
        let extra_end = name_end
            .checked_add(extra_len)
            .ok_or_else(|| "corrupt zip entry lengths".to_string())?;
        let next_pos = extra_end
            .checked_add(comment_len)
            .ok_or_else(|| "corrupt zip entry lengths".to_string())?;
        if next_pos > cd_end {
            return Err("corrupt zip entry lengths".to_string());
        }
        let name_bytes = &data[name_start..name_end];
        let name = if flags & 0x0800 != 0 {
            String::from_utf8(name_bytes.to_vec())
                .map_err(|_| "invalid UTF-8 zip entry name".to_string())?
        } else {
            String::from_utf8_lossy(name_bytes).into_owned()
        };

        if comp_size == 0xFFFFFFFF || uncomp_size == 0xFFFFFFFF || local_off == 0xFFFFFFFF {
            let mut ep = name_end;
            while ep
                .checked_add(4)
                .is_some_and(|hdr_end| hdr_end <= extra_end)
            {
                let hid = read_u16_le(data, ep)?;
                let hsz = read_u16_le(data, ep + 2)? as usize;
                let fstart = ep + 4;
                let Some(fend) = fstart.checked_add(hsz) else {
                    break;
                };
                if fend > extra_end {
                    break;
                }
                if hid == 0x0001 {
                    let mut p = fstart;
                    if uncomp_size == 0xFFFFFFFF && p.checked_add(8).is_some_and(|end| end <= fend)
                    {
                        uncomp_size = read_u64_le(data, p)?;
                        p += 8;
                    }
                    if comp_size == 0xFFFFFFFF && p.checked_add(8).is_some_and(|end| end <= fend) {
                        comp_size = read_u64_le(data, p)?;
                        p += 8;
                    }
                    if local_off == 0xFFFFFFFF && p.checked_add(8).is_some_and(|end| end <= fend) {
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
            external_attr,
        });
        pos = next_pos;
    }
    Ok(entries)
}

pub fn read_zip_entry(data: &[u8], entry: &ZipEntry, cap: u64) -> Result<Vec<u8>, String> {
    let lo = usize::try_from(entry.local_header_offset)
        .map_err(|_| format!("corrupt local header: {}", entry.name))?;
    if lo.checked_add(30).is_none_or(|end| end > data.len()) || &data[lo..lo + 4] != b"PK\x03\x04" {
        return Err(format!("corrupt local header: {}", entry.name));
    }
    let name_len = read_u16_le(data, lo + 26)? as usize;
    let extra_len = read_u16_le(data, lo + 28)? as usize;
    let payload_start = lo
        .checked_add(30)
        .and_then(|v| v.checked_add(name_len))
        .and_then(|v| v.checked_add(extra_len))
        .ok_or_else(|| format!("corrupt payload bounds: {}", entry.name))?;
    let comp_size = usize::try_from(entry.compressed_size)
        .map_err(|_| format!("corrupt payload bounds: {}", entry.name))?;
    let payload_end = payload_start
        .checked_add(comp_size)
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
            let mut decoder = DeflateDecoder::new(raw).take(cap.saturating_add(1));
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

// ── Pure-Rust ZIP archive writer (deflate + CRC32) ────────

struct WrittenZipEntry {
    name: Vec<u8>,
    method: u16,
    crc32: u32,
    comp_size: u32,
    uncomp_size: u32,
    local_offset: u32,
}

#[derive(Default)]
pub struct ZipWriter {
    buf: Vec<u8>,
    entries: Vec<WrittenZipEntry>,
    seen: HashSet<String>,
}

impl ZipWriter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_file(&mut self, name: &str, data: &[u8]) -> Result<(), String> {
        if !self.seen.insert(name.to_string()) {
            return Err(format!("duplicate zip entry: {name}"));
        }
        let name_bytes = name.as_bytes();
        if name_bytes.len() > u16::MAX as usize {
            return Err(format!("zip entry name too long: {name}"));
        }
        let uncomp_size =
            u32::try_from(data.len()).map_err(|_| format!("zip entry too large: {name}"))?;
        let crc = crc32fast::hash(data);
        let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
        encoder
            .write_all(data)
            .map_err(|e| format!("deflate write failed: {e}"))?;
        let compressed = encoder
            .finish()
            .map_err(|e| format!("deflate finish failed: {e}"))?;
        let (method, payload): (u16, &[u8]) = if compressed.len() < data.len() {
            (8, &compressed)
        } else {
            (0, data)
        };
        let comp_size = u32::try_from(payload.len())
            .map_err(|_| format!("compressed zip entry too large: {name}"))?;
        let local_offset =
            u32::try_from(self.buf.len()).map_err(|_| "zip archive exceeds 4GB".to_string())?;

        // Local file header (30 bytes + name)
        self.buf.extend_from_slice(b"PK\x03\x04");
        self.buf.extend_from_slice(&20u16.to_le_bytes()); // version needed: 2.0
        self.buf.extend_from_slice(&0x0800u16.to_le_bytes()); // UTF-8 flag
        self.buf.extend_from_slice(&method.to_le_bytes());
        self.buf.extend_from_slice(&0u16.to_le_bytes()); // mod time
        self.buf.extend_from_slice(&0x0021u16.to_le_bytes()); // mod date (1980-01-01)
        self.buf.extend_from_slice(&crc.to_le_bytes());
        self.buf.extend_from_slice(&comp_size.to_le_bytes());
        self.buf.extend_from_slice(&uncomp_size.to_le_bytes());
        self.buf
            .extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        self.buf.extend_from_slice(&0u16.to_le_bytes()); // extra len
        self.buf.extend_from_slice(name_bytes);
        self.buf.extend_from_slice(payload);

        self.entries.push(WrittenZipEntry {
            name: name_bytes.to_vec(),
            method,
            crc32: crc,
            comp_size,
            uncomp_size,
            local_offset,
        });
        Ok(())
    }

    pub fn finish(mut self) -> Result<Vec<u8>, String> {
        let cd_offset =
            u32::try_from(self.buf.len()).map_err(|_| "zip archive exceeds 4GB".to_string())?;
        let count = u16::try_from(self.entries.len())
            .map_err(|_| "zip archive exceeds 65535 entries".to_string())?;
        for entry in &self.entries {
            self.buf.extend_from_slice(b"PK\x01\x02");
            self.buf.extend_from_slice(&20u16.to_le_bytes()); // version made by
            self.buf.extend_from_slice(&20u16.to_le_bytes()); // version needed
            self.buf.extend_from_slice(&0x0800u16.to_le_bytes()); // UTF-8 flag
            self.buf.extend_from_slice(&entry.method.to_le_bytes());
            self.buf.extend_from_slice(&0u16.to_le_bytes());
            self.buf.extend_from_slice(&0x0021u16.to_le_bytes());
            self.buf.extend_from_slice(&entry.crc32.to_le_bytes());
            self.buf.extend_from_slice(&entry.comp_size.to_le_bytes());
            self.buf.extend_from_slice(&entry.uncomp_size.to_le_bytes());
            self.buf
                .extend_from_slice(&(entry.name.len() as u16).to_le_bytes());
            self.buf.extend_from_slice(&0u16.to_le_bytes()); // extra
            self.buf.extend_from_slice(&0u16.to_le_bytes()); // comment
            self.buf.extend_from_slice(&0u16.to_le_bytes()); // disk start
            self.buf.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
            self.buf.extend_from_slice(&0u32.to_le_bytes()); // external attrs
            self.buf
                .extend_from_slice(&entry.local_offset.to_le_bytes());
            self.buf.extend_from_slice(&entry.name);
        }
        let cd_end =
            u32::try_from(self.buf.len()).map_err(|_| "zip archive exceeds 4GB".to_string())?;
        let cd_size = cd_end - cd_offset;

        // End of central directory record (22 bytes)
        self.buf.extend_from_slice(b"PK\x05\x06");
        self.buf.extend_from_slice(&0u16.to_le_bytes()); // disk num
        self.buf.extend_from_slice(&0u16.to_le_bytes()); // cd disk
        self.buf.extend_from_slice(&count.to_le_bytes());
        self.buf.extend_from_slice(&count.to_le_bytes());
        self.buf.extend_from_slice(&cd_size.to_le_bytes());
        self.buf.extend_from_slice(&cd_offset.to_le_bytes());
        self.buf.extend_from_slice(&0u16.to_le_bytes()); // comment len
        Ok(self.buf)
    }
}

// ── Strict defused namespace-aware XML DOM parser ─────────

#[derive(Debug)]
pub struct XmlNode {
    pub tag: String,
    pub attrs: Vec<(String, String)>,
    pub text: String,
    pub children: Vec<XmlNode>,
}

impl Drop for XmlNode {
    fn drop(&mut self) {
        if self.children.is_empty() {
            return;
        }
        let mut stack = std::mem::take(&mut self.children);
        while let Some(mut node) = stack.pop() {
            stack.append(&mut node.children);
        }
    }
}

impl Clone for XmlNode {
    fn clone(&self) -> Self {
        enum Frame<'a> {
            Enter(&'a XmlNode),
            Finish {
                tag: String,
                attrs: Vec<(String, String)>,
                text: String,
                child_count: usize,
            },
        }
        let mut work = vec![Frame::Enter(self)];
        let mut built: Vec<XmlNode> = Vec::new();
        while let Some(frame) = work.pop() {
            match frame {
                Frame::Enter(node) => {
                    work.push(Frame::Finish {
                        tag: node.tag.clone(),
                        attrs: node.attrs.clone(),
                        text: node.text.clone(),
                        child_count: node.children.len(),
                    });
                    for child in node.children.iter().rev() {
                        work.push(Frame::Enter(child));
                    }
                }
                Frame::Finish {
                    tag,
                    attrs,
                    text,
                    child_count,
                } => {
                    let split = built.len().saturating_sub(child_count);
                    let children = built.split_off(split);
                    built.push(XmlNode {
                        tag,
                        attrs,
                        text,
                        children,
                    });
                }
            }
        }
        built.pop().unwrap_or_else(|| XmlNode {
            tag: self.tag.clone(),
            attrs: self.attrs.clone(),
            text: self.text.clone(),
            children: Vec::new(),
        })
    }
}

impl XmlNode {
    pub fn get_attr(&self, key: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    pub fn find_direct(&self, tag: &str) -> Option<&XmlNode> {
        self.children.iter().find(|c| c.tag == tag)
    }

    pub fn findall_direct(&self, tag: &str) -> Vec<&XmlNode> {
        self.children.iter().filter(|c| c.tag == tag).collect()
    }

    pub fn find_path<'a>(&'a self, path: &[&str]) -> Option<&'a XmlNode> {
        let mut cur = self;
        for seg in path {
            cur = cur.find_direct(seg)?;
        }
        Some(cur)
    }

    pub fn findall_path<'a>(&'a self, path: &[&str]) -> Vec<&'a XmlNode> {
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

    pub fn find_descendant(&self, tag: &str) -> Option<&XmlNode> {
        let mut stack: Vec<&XmlNode> = self.children.iter().rev().collect();
        while let Some(node) = stack.pop() {
            if node.tag == tag {
                return Some(node);
            }
            for child in node.children.iter().rev() {
                stack.push(child);
            }
        }
        None
    }

    pub fn iter_all<'a>(&'a self, out: &mut Vec<&'a XmlNode>) {
        let mut stack = vec![self];
        while let Some(node) = stack.pop() {
            out.push(node);
            for child in node.children.iter().rev() {
                stack.push(child);
            }
        }
    }

    pub fn iter_tag<'a>(&'a self, tag: &str, out: &mut Vec<&'a XmlNode>) {
        let mut stack = vec![self];
        while let Some(node) = stack.pop() {
            if node.tag == tag {
                out.push(node);
            }
            for child in node.children.iter().rev() {
                stack.push(child);
            }
        }
    }

    pub fn has_descendant_tag(&self, tag: &str) -> bool {
        self.find_descendant(tag).is_some()
    }

    pub fn count_parent_child(&self, parent_tag: &str, child_tag: &str) -> usize {
        let mut count = 0;
        let mut stack = vec![self];
        while let Some(node) = stack.pop() {
            if node.tag == parent_tag {
                count += node.children.iter().filter(|c| c.tag == child_tag).count();
            }
            for child in node.children.iter().rev() {
                stack.push(child);
            }
        }
        count
    }

    pub fn collect_text(&self, out: &mut String) {
        let mut stack = vec![self];
        while let Some(node) = stack.pop() {
            out.push_str(&node.text);
            for child in node.children.iter().rev() {
                stack.push(child);
            }
        }
    }
}

pub fn xml_unescape_strict(s: &str) -> Result<String, String> {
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

pub fn parse_xml_strict(raw_bytes: &[u8]) -> Result<XmlNode, String> {
    let text_raw = std::str::from_utf8(raw_bytes).map_err(|e| format!("invalid UTF-8 XML: {e}"))?;
    let text = text_raw.strip_prefix('\u{feff}').unwrap_or(text_raw);
    let bytes = text.as_bytes();
    let n = bytes.len();
    let mut i = 0usize;
    let mut stack: Vec<(String, XmlNode, bool)> = Vec::new();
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
            if let Some(top) = stack.last_mut() {
                let decoded = xml_unescape_strict(chunk)?;
                top.1.text.push_str(&decoded);
            } else if !chunk.trim().is_empty() {
                return Err("unexpected character data outside root element".to_string());
            }
            continue;
        }
        if text[i..].starts_with("<!--") {
            let end = text[i + 4..]
                .find("-->")
                .ok_or_else(|| "unclosed XML comment".to_string())?;
            i = i + 4 + end + 3;
            continue;
        }
        if text[i..].starts_with("<?") {
            let end = text[i + 2..]
                .find("?>")
                .ok_or_else(|| "unclosed XML processing instruction".to_string())?;
            i = i + 2 + end + 2;
            continue;
        }
        if text[i..].starts_with("<![CDATA[") {
            let top = stack
                .last_mut()
                .ok_or_else(|| "CDATA outside root element".to_string())?;
            let end = text[i + 9..]
                .find("]]>")
                .ok_or_else(|| "unclosed CDATA".to_string())?;
            top.1.text.push_str(&text[i + 9..i + 9 + end]);
            i = i + 9 + end + 3;
            continue;
        }
        if text[i..].starts_with("<!") {
            return Err("DTD/entity declarations are forbidden in OOXML".to_string());
        }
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
            let (open_raw, node, pushed_ns) = stack
                .pop()
                .ok_or_else(|| format!("unexpected closing tag </{raw_name}>"))?;
            if pushed_ns {
                ns_stack.pop();
            }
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
        let pushed_ns = !scope.is_empty();
        if pushed_ns {
            ns_stack.push(scope);
        }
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
            text: String::new(),
            children: Vec::new(),
        };
        if self_closing {
            if pushed_ns {
                ns_stack.pop();
            }
            if let Some(parent) = stack.last_mut() {
                parent.1.children.push(node);
            } else {
                root = Some(node);
            }
        } else {
            stack.push((raw_tag, node, pushed_ns));
        }
    }

    if !stack.is_empty() {
        return Err("unclosed XML element(s)".to_string());
    }
    root.ok_or_else(|| "empty XML document".to_string())
}

// ── Image header dimension probing (PNG / JPEG / GIF / WebP) ──

pub fn probe_image_size(data: &[u8]) -> Option<(u32, u32)> {
    // PNG: 8-byte sig + length(4) + "IHDR"(4) + width(4 BE) + height(4 BE)
    if data.len() >= 24 && &data[0..8] == b"\x89PNG\r\n\x1a\n" && &data[12..16] == b"IHDR" {
        let w = u32::from_be_bytes([data[16], data[17], data[18], data[19]]);
        let h = u32::from_be_bytes([data[20], data[21], data[22], data[23]]);
        if w > 0 && h > 0 {
            return Some((w, h));
        }
    }
    // GIF: "GIF87a" or "GIF89a" + width(2 LE) + height(2 LE)
    if data.len() >= 10 && (&data[0..6] == b"GIF87a" || &data[0..6] == b"GIF89a") {
        let w = u16::from_le_bytes([data[6], data[7]]) as u32;
        let h = u16::from_le_bytes([data[8], data[9]]) as u32;
        if w > 0 && h > 0 {
            return Some((w, h));
        }
    }
    // WebP: RIFF....WEBP
    if data.len() >= 30 && &data[0..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        let chunk = &data[12..16];
        if chunk == b"VP8X" && data.len() >= 30 {
            let w = 1 + (data[24] as u32 | ((data[25] as u32) << 8) | ((data[26] as u32) << 16));
            let h = 1 + (data[27] as u32 | ((data[28] as u32) << 8) | ((data[29] as u32) << 16));
            return Some((w, h));
        }
        if chunk == b"VP8 " && data.len() >= 30 && &data[23..26] == b"\x9d\x01\x2a" {
            let w = (u16::from_le_bytes([data[26], data[27]]) & 0x3FFF) as u32;
            let h = (u16::from_le_bytes([data[28], data[29]]) & 0x3FFF) as u32;
            if w > 0 && h > 0 {
                return Some((w, h));
            }
        }
        if chunk == b"VP8L" && data.len() >= 25 && data[20] == 0x2F {
            let bits = u32::from_le_bytes([data[21], data[22], data[23], data[24]]);
            let w = (bits & 0x3FFF) + 1;
            let h = ((bits >> 14) & 0x3FFF) + 1;
            return Some((w, h));
        }
    }
    // JPEG: FF D8 ... SOF0..SOF15
    if data.len() >= 4 && data[0] == 0xFF && data[1] == 0xD8 {
        let mut i = 2usize;
        while i + 4 <= data.len() {
            while i < data.len() && data[i] != 0xFF {
                i += 1;
            }
            while i < data.len() && data[i] == 0xFF {
                i += 1;
            }
            if i >= data.len() {
                break;
            }
            let marker = data[i];
            i += 1;
            if marker == 0xD9 || marker == 0xDA {
                break;
            }
            if matches!(marker, 0x01 | 0xD0..=0xD8) {
                continue;
            }
            if i + 2 > data.len() {
                break;
            }
            let seg_len = u16::from_be_bytes([data[i], data[i + 1]]) as usize;
            if seg_len < 2 || i + seg_len > data.len() {
                break;
            }
            let is_sof = matches!(
                marker,
                0xC0 | 0xC1
                    | 0xC2
                    | 0xC3
                    | 0xC5
                    | 0xC6
                    | 0xC7
                    | 0xC9
                    | 0xCA
                    | 0xCB
                    | 0xCD
                    | 0xCE
                    | 0xCF
            );
            if is_sof && seg_len >= 7 {
                let h = u16::from_be_bytes([data[i + 3], data[i + 4]]) as u32;
                let w = u16::from_be_bytes([data[i + 5], data[i + 6]]) as u32;
                if w > 0 && h > 0 {
                    return Some((w, h));
                }
            }
            i += seg_len;
        }
    }
    None
}

// ── Atomic file write helper ──────────────────────────────

#[cfg(test)]
fn open_atomic_temp(tmp: &Path) -> std::io::Result<std::fs::File> {
    #[cfg(unix)]
    {
        use rustix::fs::{open, Mode, OFlags};
        open(
            tmp,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )
        .map(std::fs::File::from)
        .map_err(std::io::Error::from)
    }
    #[cfg(not(unix))]
    {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(tmp)
    }
}

pub fn atomic_write_bytes(path: &Path, data: &[u8]) -> Result<(), String> {
    let opts = tofu_bytes_util::fs_safe::AtomicWriteOptions {
        unix_mode: Some(0o600),
        create_parents: true,
        private_parents: false,
        reject_symlink_target: false,
        sync_file: true,
        sync_parent_dir: true,
        ..tofu_bytes_util::fs_safe::AtomicWriteOptions::default()
    };
    tofu_bytes_util::fs_safe::write_file_atomic_with_options(path, data, opts)
        .map_err(|e| e.to_string())
}

pub fn atomic_write_text(path: &Path, text: &str) -> Result<(), String> {
    atomic_write_bytes(path, text.as_bytes())
}

pub fn detect_image_ext(path_or_url: &str, bytes: &[u8]) -> &'static str {
    if bytes.len() >= 8 && &bytes[0..8] == b"\x89PNG\r\n\x1a\n" {
        return ".png";
    }
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        return ".jpg";
    }
    if bytes.len() >= 6 && (&bytes[0..6] == b"GIF87a" || &bytes[0..6] == b"GIF89a") {
        return ".gif";
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return ".webp";
    }
    let lower = path_or_url
        .split('?')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
        ".jpg"
    } else if lower.ends_with(".gif") {
        ".gif"
    } else if lower.ends_with(".webp") {
        ".webp"
    } else if lower.ends_with(".svg") {
        ".svg"
    } else {
        ".png"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "tofu-ooxml-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn posix_path_normalization_rels_and_escaping_behave_strictly() {
        assert_eq!(posix_normpath(""), ".");
        assert_eq!(
            posix_normpath("ppt/slides/../media/./img1.png"),
            "ppt/media/img1.png"
        );
        assert_eq!(posix_normpath("/a/b/../../c"), "/c");
        assert_eq!(posix_normpath("../a/b"), "../a/b");
        assert_eq!(
            posix_split("ppt/slides/slide1.xml"),
            ("ppt/slides", "slide1.xml")
        );
        assert_eq!(posix_split("slide1.xml"), ("", "slide1.xml"));
        assert_eq!(
            posix_join("ppt/slides", "../media/a.png"),
            "ppt/slides/../media/a.png"
        );
        assert_eq!(
            resolve_rel_target("ppt/slides", "../media/img1.png"),
            "ppt/media/img1.png"
        );
        assert_eq!(
            resolve_rel_target("ppt/slides", "/ppt/theme/theme1.xml"),
            "ppt/theme/theme1.xml"
        );
        assert_eq!(
            rels_part_for("ppt/slides/slide1.xml"),
            "ppt/slides/_rels/slide1.xml.rels"
        );
        assert_eq!(rels_part_for("root.xml"), "_rels/root.xml.rels");
        assert_eq!(local_name(&clark(NS_P, "sld")), "sld");

        // xml_escape strips illegal XML 1.0 control chars while preserving tab/LF/CR.
        assert_eq!(
            xml_escape("a\x00\x07\tb\nc\r<tag attr=\"1\" '2'>&"),
            "a\tb\nc\r&lt;tag attr=&quot;1&quot; &apos;2&apos;&gt;&amp;"
        );
        assert_eq!(html_escape_no_quote("<a>\"'&"), "&lt;a&gt;\"'&amp;");
        assert_eq!(html_escape_quote("<a>\"'&"), "&lt;a&gt;&quot;&#x27;&amp;");
    }

    #[test]
    fn strict_xml_parser_resolves_namespaces_and_forbids_dtd_or_malformed_markup() {
        let xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<p:sld xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
  <!-- comment -->
  <p:cSld name="Slide &amp; 1"><a:t><![CDATA[raw <text> & ok]]></a:t></p:cSld>
</p:sld>"#;
        let root = parse_xml_strict(xml).unwrap();
        assert_eq!(root.tag, clark(NS_P, "sld"));
        let csld = root.find_direct(&clark(NS_P, "cSld")).unwrap();
        assert_eq!(csld.get_attr("name"), Some("Slide & 1"));
        let text_node = csld.find_direct(&clark(NS_A, "t")).unwrap();
        assert_eq!(text_node.text, "raw <text> & ok");

        // DTD / XXE declarations are strictly refused.
        let xxe = b"<?xml version=\"1.0\"?><!DOCTYPE foo [<!ENTITY xxe SYSTEM \"file:///etc/passwd\">]><foo>&xxe;</foo>";
        let dtd_err = parse_xml_strict(xxe).unwrap_err();
        assert!(
            dtd_err.contains("DTD") || dtd_err.contains("DOCTYPE") || dtd_err.contains("forbidden"),
            "{dtd_err}"
        );

        // Mismatched tags fail closed.
        let mismatch = parse_xml_strict(b"<a><b></a></b>").unwrap_err();
        assert!(
            mismatch.contains("mismatched")
                || mismatch.contains("unclosed")
                || mismatch.contains("tag"),
            "{mismatch}"
        );
    }

    #[test]
    fn zip_writer_and_bounded_reader_verify_crc_caps_and_image_headers() {
        let mut zw = ZipWriter::new();
        let big = "OOXML slide payload line\n".repeat(40);
        zw.add_file("ppt/slides/slide1.xml", big.as_bytes())
            .unwrap();
        zw.add_file("short.txt", b"hi").unwrap();
        assert_eq!(
            zw.add_file("short.txt", b"dup").unwrap_err(),
            "duplicate zip entry: short.txt"
        );
        let mut archive = zw.finish().unwrap();

        let entries = parse_zip_directory(&archive).unwrap();
        assert_eq!(entries.len(), 2);
        let slide_data = read_zip_entry(&archive, &entries[0], 10_000).unwrap();
        assert_eq!(slide_data, big.as_bytes());
        let short_data = read_zip_entry(&archive, &entries[1], 10_000).unwrap();
        assert_eq!(short_data, b"hi");

        // Exceeding read cap fails closed.
        let cap_err = read_zip_entry(&archive, &entries[0], 16).unwrap_err();
        assert!(
            cap_err.contains("exceeds")
                || cap_err.contains("limit")
                || cap_err.contains("cap")
                || cap_err.contains("large"),
            "{cap_err}"
        );

        // Flipping a byte inside stored entry triggers CRC mismatch refusal.
        let short_off = entries[1].local_header_offset as usize + 30 + "short.txt".len();
        archive[short_off] ^= 0xFF;
        let crc_err = read_zip_entry(&archive, &entries[1], 1024).unwrap_err();
        assert!(crc_err.to_ascii_lowercase().contains("crc"), "{crc_err}");

        assert_eq!(
            parse_zip_directory(b"not a zip").unwrap_err(),
            "File is not a zip file"
        );

        // Image header probing for PNG, GIF89a, and minimal JPEG SOF0.
        let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        png.extend_from_slice(&[0, 0, 0, 13, b'I', b'H', b'D', b'R']);
        png.extend_from_slice(&320u32.to_be_bytes());
        png.extend_from_slice(&180u32.to_be_bytes());
        assert_eq!(probe_image_size(&png), Some((320, 180)));
        assert_eq!(detect_image_ext("x.bin", &png), ".png");

        let gif = b"GIF89a\x40\x01\xf0\x00";
        assert_eq!(probe_image_size(gif), Some((320, 240)));
        assert_eq!(detect_image_ext("x", gif), ".gif");

        let jpeg = [
            0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x0B, 0x08, 0x00, 0x64, 0x00, 0xC8, 0x03, 0x01, 0xFF,
            0xD9,
        ];
        assert_eq!(probe_image_size(&jpeg), Some((200, 100)));
        assert_eq!(detect_image_ext("x", &jpeg), ".jpg");

        let dir = temp_dir("atomic");
        let target = dir.join("nested/out.txt");
        atomic_write_text(&target, "hello atomic").unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "hello atomic");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn atomic_write_bytes_uses_0600_avoids_symlinks_and_preserves_existing_temp_on_error() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        use std::sync::Arc;

        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let dir = temp_dir("atomic-sec");
        let _guard = Cleanup(dir.clone());

        // New file is created with mode 0o600.
        let target = dir.join("out.bin");
        atomic_write_bytes(&target, b"orig").expect("initial atomic write");
        let mode = std::fs::symlink_metadata(&target)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "atomic_write_bytes must create 0o600 file");

        // Pre-existing temp file is neither overwritten nor deleted, and target is untouched.
        let existing_tmp = dir.join("existing.tmp");
        std::fs::write(&existing_tmp, b"keep-tmp").unwrap();
        assert!(
            open_atomic_temp(&existing_tmp).is_err(),
            "existing temp path must fail exclusively"
        );
        assert_eq!(std::fs::read(&existing_tmp).unwrap(), b"keep-tmp");
        assert_eq!(std::fs::read(&target).unwrap(), b"orig");

        // Symlinked temp path (existing and dangling) is neither followed nor removed.
        for existing in [true, false] {
            let victim = dir.join(format!("victim-{existing}"));
            if existing {
                std::fs::write(&victim, b"keep-victim").unwrap();
            }
            let link_tmp = dir.join(format!("link-{existing}.tmp"));
            symlink(&victim, &link_tmp).unwrap();
            assert!(
                open_atomic_temp(&link_tmp).is_err(),
                "symlink temp path must fail (existing={existing})"
            );
            assert!(std::fs::symlink_metadata(&link_tmp)
                .unwrap()
                .file_type()
                .is_symlink());
            if existing {
                assert_eq!(std::fs::read(&victim).unwrap(), b"keep-victim");
            } else {
                assert!(
                    !victim.exists(),
                    "dangling symlink target must not be created"
                );
            }
            assert_eq!(std::fs::read(&target).unwrap(), b"orig");
        }

        // Rename error (target is a directory) cleans up the created temp file.
        let dir_target = dir.join("is-a-dir");
        std::fs::create_dir(&dir_target).unwrap();
        assert!(atomic_write_bytes(&dir_target, b"data").is_err());
        assert!(dir_target.is_dir());
        let leftover: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| {
                entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| name.starts_with(".is-a-dir."))
            })
            .collect();
        assert!(leftover.is_empty(), "temp file leaked: {leftover:?}");

        // Concurrent atomic writes do not collide on temp file names.
        let shared = Arc::new(dir.join("concurrent.bin"));
        let mut handles = Vec::new();
        for worker in 0..8usize {
            let path = Arc::clone(&shared);
            handles.push(std::thread::spawn(move || {
                for iter in 0..16usize {
                    let payload = format!("w{worker}-i{iter}");
                    atomic_write_bytes(&path, payload.as_bytes()).expect("concurrent atomic write");
                }
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        let final_text = std::fs::read_to_string(&*shared).unwrap();
        assert!(
            final_text.starts_with('w'),
            "unexpected final content: {final_text}"
        );
    }

    #[test]
    fn deeply_nested_xml_parses_traverses_clones_and_drops_without_stack_overflow() {
        const DEPTH: usize = 25_000;
        let mut xml = String::with_capacity(DEPTH * 7 + 8);
        for _ in 0..DEPTH {
            xml.push_str("<a>");
        }
        xml.push_str("leaf");
        for _ in 0..DEPTH {
            xml.push_str("</a>");
        }
        let root = parse_xml_strict(xml.as_bytes()).expect("parse deep xml");
        let mut all = Vec::new();
        root.iter_all(&mut all);
        assert_eq!(all.len(), DEPTH);
        let mut text = String::new();
        root.collect_text(&mut text);
        assert_eq!(text, "leaf");
        assert!(root.has_descendant_tag("a"));
        assert_eq!(root.count_parent_child("a", "a"), DEPTH - 1);
        let cloned = root.clone();
        assert_eq!(cloned.count_parent_child("a", "a"), DEPTH - 1);
        drop(cloned);
        drop(root);
    }

    #[test]
    fn zip_readers_reject_overflowing_offsets_and_u64_max_cap_cleanly() {
        let mut zw = ZipWriter::new();
        zw.add_file("ok.txt", b"hello world").unwrap();
        let archive = zw.finish().unwrap();

        // u64::MAX cap must not overflow `cap + 1` in deflate reader.
        let entries = parse_zip_directory(&archive).unwrap();
        assert_eq!(
            read_zip_entry(&archive, &entries[0], u64::MAX).unwrap(),
            b"hello world"
        );

        // Overflowing local_header_offset and compressed_size return Err instead of panicking.
        let mut bad_lo = entries[0].clone();
        bad_lo.local_header_offset = u64::MAX - 5;
        assert!(read_zip_entry(&archive, &bad_lo, 1024).is_err());

        let mut bad_comp = entries[0].clone();
        bad_comp.compressed_size = u64::MAX - 5;
        assert!(read_zip_entry(&archive, &bad_comp, 1024).is_err());

        // Malformed ZIP64 locator with overflowing z64_off = u64::MAX - 4 must return Err cleanly.
        let mut crafted = vec![0u8; 42];
        // Zip64 EOCD locator at offset 0 (20 bytes)
        crafted[0..4].copy_from_slice(b"PK\x06\x07");
        crafted[8..16].copy_from_slice(&(u64::MAX - 4).to_le_bytes());
        // EOCD at offset 20 (22 bytes) with sentinels triggering Zip64 branch
        crafted[20..24].copy_from_slice(b"PK\x05\x06");
        crafted[30..32].copy_from_slice(&0xFFFFu16.to_le_bytes());
        crafted[32..36].copy_from_slice(&0xFFFFFFFFu32.to_le_bytes());
        crafted[36..40].copy_from_slice(&0xFFFFFFFFu32.to_le_bytes());
        assert!(parse_zip_directory(&crafted).is_err());
    }
}
