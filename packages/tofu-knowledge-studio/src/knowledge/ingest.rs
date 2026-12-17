//! Format sniffing and pure-Rust extraction for local knowledge documents
//! (streaming ZIP/ODF/EPUB, OLE2/CFBF sniffer, RTF, delimited CSV/TSV,
//! repeated PDF margin stripping, HTML fallback text extraction, and scanned-PDF helpers).

use crate::error::{StudioError, StudioResult};
use crate::knowledge::assets::detect_image_mime_bytes;
use crate::knowledge::chunking::{py_splitlines, py_trim, py_trim_start};
use crate::knowledge::open_payload_source;
use crate::knowledge::search::py_casefold;
use crate::knowledge::tables::render_markdown_table;
use crate::knowledge::xml_lite::{parse_xml_bytes, XmlElement, XmlNode};
use crate::util::char_prefix;
use crate::zip_util::ZipReader;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::sync::OnceLock;

const OLE_MAGIC: &[u8] = b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1";

pub const PLAIN_EXTENSIONS: &[&str] = &[
    ".txt",
    ".md",
    ".markdown",
    ".csv",
    ".tsv",
    ".json",
    ".jsonl",
    ".xml",
    ".html",
    ".htm",
    ".yaml",
    ".yml",
    ".toml",
    ".ini",
    ".cfg",
    ".rst",
    ".log",
    ".tex",
    ".bib",
    ".srt",
    ".vtt",
    ".sql",
    ".py",
    ".js",
    ".ts",
    ".java",
    ".c",
    ".cpp",
    ".h",
    ".hpp",
    ".go",
    ".rs",
    ".rb",
    ".php",
    ".sh",
    ".bash",
    ".zsh",
    ".css",
    ".scss",
    ".less",
    ".r",
    ".m",
    ".swift",
];

fn is_plain_ext(ext: &str) -> bool {
    PLAIN_EXTENSIONS.contains(&ext)
}

/// Format an unsigned integer with US thousands commas (matching Python `f'{n:,}'`).
pub fn format_commas(n: u64) -> String {
    let s = n.to_string();
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, &b) in bytes.iter().enumerate() {
        if i > 0 && (bytes.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(b as char);
    }
    out
}

/// Python-equivalent `os.path.splitext(filename)[1].lower()`.
pub fn py_splitext_ext(filename: &str) -> String {
    // Take part after last path separator ('/' or '\' on POSIX/mixed inputs; os.path.splitext on Linux uses '/')
    let sep_idx = filename.rfind('/');
    let base = match sep_idx {
        Some(i) => &filename[i + 1..],
        None => filename,
    };
    let Some(dot_idx) = base.rfind('.') else {
        return String::new();
    };
    // Leading dots like ".bashrc" or "...foo" have no extension if everything before dot_idx is '.'
    if base[..dot_idx].bytes().all(|b| b == b'.') {
        return String::new();
    }
    base[dot_idx..].to_ascii_lowercase()
}

fn read_u16_le(buf: &[u8], off: usize) -> Option<u16> {
    let s = buf.get(off..off + 2)?;
    Some(u16::from_le_bytes([s[0], s[1]]))
}

fn read_u32_le(buf: &[u8], off: usize) -> Option<u32> {
    let s = buf.get(off..off + 4)?;
    Some(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

/// Pure-Rust OLE2 / Compound File Binary Format (CFBF) directory stream sniffer.
/// Inspects only the CFBF header, FAT chain, and directory sectors from any `Read + Seek`.
fn sniff_ole_stream_paths<R: Read + Seek>(src: &mut R) -> Result<HashSet<String>, String> {
    let file_len = src.seek(SeekFrom::End(0)).map_err(|e| e.to_string())?;
    if file_len < 512 {
        return Err("truncated OLE2 header".into());
    }
    src.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
    let mut hdr = [0u8; 512];
    src.read_exact(&mut hdr).map_err(|e| e.to_string())?;
    if !hdr.starts_with(OLE_MAGIC) {
        return Err("not an OLE2 container".into());
    }

    let sector_shift = read_u16_le(&hdr, 30).unwrap_or(9);
    if !(7..=16).contains(&sector_shift) {
        return Err("invalid OLE2 sector shift".into());
    }
    let sector_size = 1usize << sector_shift;
    let first_dir_sector = read_u32_le(&hdr, 48).unwrap_or(0xFFFF_FFFE);
    let mut first_difat_sector = read_u32_le(&hdr, 68).unwrap_or(0xFFFF_FFFE);
    let num_difat_sectors = read_u32_le(&hdr, 72).unwrap_or(0).min(1024);

    let mut fat_sectors: Vec<u32> = Vec::new();
    for i in 0..109 {
        let s = read_u32_le(&hdr, 76 + i * 4).unwrap_or(0xFFFF_FFFF);
        if s < 0xFFFF_FFFC {
            fat_sectors.push(s);
        }
    }

    // Follow additional DIFAT sectors if any.
    let mut visited_difat: HashSet<u32> = HashSet::new();
    let entries_per_sector = sector_size / 4;
    let mut sec_buf = vec![0u8; sector_size];
    for _ in 0..num_difat_sectors {
        if first_difat_sector >= 0xFFFF_FFFC || !visited_difat.insert(first_difat_sector) {
            break;
        }
        let off = (u64::from(first_difat_sector) + 1).saturating_mul(sector_size as u64);
        if off.saturating_add(sector_size as u64) > file_len {
            break;
        }
        src.seek(SeekFrom::Start(off)).map_err(|e| e.to_string())?;
        src.read_exact(&mut sec_buf).map_err(|e| e.to_string())?;
        for i in 0..entries_per_sector.saturating_sub(1) {
            let s = read_u32_le(&sec_buf, i * 4).unwrap_or(0xFFFF_FFFF);
            if s < 0xFFFF_FFFC {
                fat_sectors.push(s);
            }
        }
        first_difat_sector =
            read_u32_le(&sec_buf, (entries_per_sector - 1) * 4).unwrap_or(0xFFFF_FFFE);
    }

    // Build FAT table (bounded to reasonable number of FAT sectors to guard against malformed inputs).
    let mut fat: Vec<u32> = Vec::new();
    for &fs in fat_sectors.iter().take(4096) {
        let off = (u64::from(fs) + 1).saturating_mul(sector_size as u64);
        if off.saturating_add(sector_size as u64) > file_len {
            break;
        }
        src.seek(SeekFrom::Start(off)).map_err(|e| e.to_string())?;
        src.read_exact(&mut sec_buf).map_err(|e| e.to_string())?;
        for i in 0..entries_per_sector {
            fat.push(read_u32_le(&sec_buf, i * 4).unwrap_or(0xFFFF_FFFF));
        }
    }

    // Follow directory sector chain and collect 128-byte directory entries.
    #[derive(Clone)]
    struct DirEntry {
        name_lower: String,
        obj_type: u8,
        left: u32,
        right: u32,
        child: u32,
    }

    let mut entries: Vec<DirEntry> = Vec::new();
    let mut cur_sec = first_dir_sector;
    let mut visited_dir: HashSet<u32> = HashSet::new();
    while cur_sec < 0xFFFF_FFFC && visited_dir.insert(cur_sec) && visited_dir.len() <= 2048 {
        let off = (u64::from(cur_sec) + 1).saturating_mul(sector_size as u64);
        if off.saturating_add(sector_size as u64) > file_len {
            break;
        }
        src.seek(SeekFrom::Start(off)).map_err(|e| e.to_string())?;
        src.read_exact(&mut sec_buf).map_err(|e| e.to_string())?;
        for chunk in sec_buf.chunks_exact(128) {
            let obj_type = chunk[66];
            let name_bytes = (read_u16_le(chunk, 64).unwrap_or(0) as usize).min(64);
            let mut u16s = Vec::with_capacity(name_bytes / 2);
            for pair in chunk[..name_bytes].chunks_exact(2) {
                let code = u16::from_le_bytes([pair[0], pair[1]]);
                if code == 0 {
                    break;
                }
                u16s.push(code);
            }
            let name_lower = String::from_utf16_lossy(&u16s).to_lowercase();
            let left = read_u32_le(chunk, 68).unwrap_or(0xFFFF_FFFF);
            let right = read_u32_le(chunk, 72).unwrap_or(0xFFFF_FFFF);
            let child = read_u32_le(chunk, 76).unwrap_or(0xFFFF_FFFF);
            entries.push(DirEntry {
                name_lower,
                obj_type,
                left,
                right,
                child,
            });
        }
        cur_sec = fat.get(cur_sec as usize).copied().unwrap_or(0xFFFF_FFFE);
    }

    let mut paths: HashSet<String> = HashSet::new();
    if entries.is_empty() {
        return Ok(paths);
    }

    // Walk RB-tree from root's child to mirror `olefile.OleFileIO.listdir()`.
    let mut stack: Vec<(u32, String)> = Vec::new();
    let mut seen_nodes: HashSet<u32> = HashSet::new();
    if entries[0].child < entries.len() as u32 {
        stack.push((entries[0].child, String::new()));
    }
    while let Some((idx, prefix)) = stack.pop() {
        if (idx as usize) >= entries.len() || !seen_nodes.insert(idx) {
            continue;
        }
        let e = &entries[idx as usize];
        if e.left < entries.len() as u32 {
            stack.push((e.left, prefix.clone()));
        }
        if e.right < entries.len() as u32 {
            stack.push((e.right, prefix.clone()));
        }
        if e.obj_type == 0 || e.name_lower.is_empty() {
            continue;
        }
        let full = if prefix.is_empty() {
            e.name_lower.clone()
        } else {
            format!("{prefix}/{}", e.name_lower)
        };
        if e.obj_type == 2 {
            paths.insert(full);
        } else if e.obj_type == 1 && e.child < entries.len() as u32 {
            stack.push((e.child, full));
        }
    }

    Ok(paths)
}

fn safe_package_kind<R: Read + Seek>(src: &mut R) -> StudioResult<&'static str> {
    src.seek(SeekFrom::Start(0)).map_err(|e| {
        StudioError::knowledge_ingest_error(format!("Invalid ZIP/Office container: {e}"))
    })?;
    let mut zip = ZipReader::open(src, None, None).map_err(|e| {
        StudioError::knowledge_ingest_error(format!("Invalid ZIP/Office container: {e}"))
    })?;
    let names: HashSet<String> = zip.entries.iter().map(|e| e.name.to_lowercase()).collect();
    let mimetype = match zip.find_index("mimetype") {
        Some(idx) => {
            if zip.entries[idx].is_encrypted() {
                String::new()
            } else {
                let info = zip.entries[idx].clone();
                let mut buf = Vec::with_capacity(256);
                match zip.stream_entry_with_crc(&info, Some(65_536), |chunk| {
                    if buf.len() < 256 {
                        let take = (256 - buf.len()).min(chunk.len());
                        buf.extend_from_slice(&chunk[..take]);
                    }
                    Ok(())
                }) {
                    Ok(_) => {
                        let ascii: String = buf
                            .into_iter()
                            .filter(|b| b.is_ascii())
                            .map(char::from)
                            .collect();
                        ascii.trim().to_ascii_lowercase()
                    }
                    Err(err)
                        if err.contains("Bad CRC-32") || err.contains("Invalid local header") =>
                    {
                        return Err(StudioError::knowledge_ingest_error(format!(
                            "Invalid ZIP/Office container: {err}"
                        )));
                    }
                    Err(_) => String::new(),
                }
            }
        }
        None => String::new(),
    };

    if names.contains("word/document.xml") {
        return Ok(".docx");
    }
    if names.contains("xl/workbook.xml") {
        return Ok(".xlsx");
    }
    if names.contains("ppt/presentation.xml") {
        return Ok(".pptx");
    }
    if mimetype == "application/vnd.oasis.opendocument.text" {
        return Ok(".odt");
    }
    if mimetype == "application/vnd.oasis.opendocument.spreadsheet" {
        return Ok(".ods");
    }
    if mimetype == "application/vnd.oasis.opendocument.presentation" {
        return Ok(".odp");
    }
    if mimetype == "application/epub+zip" || names.contains("meta-inf/container.xml") {
        return Ok(".epub");
    }
    Ok("")
}

fn trim_ascii_whitespace_start(bytes: &[u8]) -> &[u8] {
    let mut i = 0usize;
    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c) {
        i += 1;
    }
    &bytes[i..]
}

/// RPC: `knowledge_detect_kind`
pub fn op_detect_kind(payload: &Value) -> StudioResult<Value> {
    let filename = payload
        .get("filename")
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut source = open_payload_source(payload, "path", "bytes_b64")?;
    detect_document_kind(filename, &mut source).map(Value::String)
}

pub(super) fn detect_document_kind<R: Read + Seek>(
    filename: &str,
    src: &mut R,
) -> StudioResult<String> {
    let ext = py_splitext_ext(filename);
    let mut probe = Vec::with_capacity(8192);
    src.seek(SeekFrom::Start(0))
        .and_then(|_| src.take(8192).read_to_end(&mut probe))
        .map_err(|e| StudioError::os_error(format!("failed to read probe bytes: {e}")))?;

    let image_mime = detect_image_mime_bytes(&probe);
    if !image_mime.is_empty() {
        let img_ext = match image_mime {
            "image/png" => ".png",
            "image/jpeg" => ".jpg",
            "image/gif" => ".gif",
            "image/webp" => ".webp",
            "image/bmp" => ".bmp",
            _ => "",
        };
        if !img_ext.is_empty() {
            return Ok(img_ext.to_owned());
        }
    }

    if probe.starts_with(b"%PDF-") {
        return Ok(".pdf".into());
    }
    if probe.starts_with(b"PK\x03\x04") {
        let kind = safe_package_kind(src)?;
        if !kind.is_empty() {
            return Ok(kind.to_owned());
        }
        return Err(StudioError::knowledge_ingest_error(
            "ZIP archives are not knowledge documents",
        ));
    }
    if probe.starts_with(OLE_MAGIC) {
        if matches!(ext.as_str(), ".doc" | ".xls" | ".ppt") {
            return Ok(ext);
        }
        if let Ok(paths) = sniff_ole_stream_paths(src) {
            if paths.contains("worddocument") {
                return Ok(".doc".into());
            }
            if paths.contains("workbook") || paths.contains("book") {
                return Ok(".xls".into());
            }
            if paths.contains("powerpoint document") {
                return Ok(".ppt".into());
            }
        }
        return Err(StudioError::knowledge_ingest_error(
            "Unrecognized legacy Office document",
        ));
    }

    if probe.starts_with(b"\xef\xbb\xbf")
        || probe.starts_with(b"\xff\xfe")
        || probe.starts_with(b"\xfe\xff")
        || probe.starts_with(b"\xff\xfe\x00\x00")
        || probe.starts_with(b"\x00\x00\xfe\xff")
    {
        return Ok(if is_plain_ext(&ext) {
            ext
        } else {
            ".txt".into()
        });
    }

    let trimmed = trim_ascii_whitespace_start(&probe);
    if trimmed.len() >= 5 && trimmed[..5].eq_ignore_ascii_case(b"{\\rtf") {
        return Ok(".rtf".into());
    }
    if is_plain_ext(&ext) || ext == ".rtf" || ext == ".eml" {
        return Ok(ext);
    }

    if probe.is_empty() {
        return Err(StudioError::knowledge_ingest_error("Empty file"));
    }
    let nul_count = probe.iter().filter(|&&b| b == 0).count();
    let controls = probe
        .iter()
        .filter(|&&b| b < 8 || (b > 13 && b < 32))
        .count();
    let probe_len = probe.len() as f64;
    if (nul_count as f64 / probe_len) < 0.08 && (controls as f64 / probe_len) < 0.20 {
        return Ok(".txt".into());
    }
    let label = if ext.is_empty() {
        "unknown"
    } else {
        ext.as_str()
    };
    Err(StudioError::knowledge_ingest_error(format!(
        "Unsupported or binary file type: {label}"
    )))
}

fn decode_cp1252_byte(b: u8) -> char {
    // Match Python's strict cp1252 codec with errors='replace'.
    if matches!(b, 0x81 | 0x8D | 0x8F | 0x90 | 0x9D) {
        return '\u{FFFD}';
    }
    let bytes = [b];
    let (cow, _) = encoding_rs::WINDOWS_1252.decode_without_bom_handling(&bytes);
    cow.chars().next().unwrap_or('\u{FFFD}')
}

/// Maximum RTF control token length enforced by the parser grammar:
/// `\` + up to 32 ASCII letters + optional `-` + up to 10 ASCII digits + optional space.
const RTF_MAX_CONTROL_WORD_BYTES: usize = 32;
const RTF_MAX_CONTROL_ARG_BYTES: usize = 10;
const RTF_MAX_TOKEN_BYTES: usize =
    1 + RTF_MAX_CONTROL_WORD_BYTES + 1 + RTF_MAX_CONTROL_ARG_BYTES + 1;

/// Streaming read buffer size matching `ByteSource::read_prefix` / `detect_document_kind`
/// (`std::io::BufReader` default buffer size).
const STREAM_READ_CHUNK_BYTES: usize = 8192;

/// Maximum BOM length (UTF-32 LE/BE) and encoded bytes per Unicode scalar value
/// across UTF-8 (RFC 3629), UTF-16, UTF-32, GB18030, GBK, and Latin-1.
const MAX_PLAINTEXT_BOM_BYTES: usize = 4;
const MAX_PLAINTEXT_BYTES_PER_CHAR: usize = 4;

fn is_py_ws(ch: char) -> bool {
    let mut buf = [0u8; 4];
    py_trim(ch.encode_utf8(&mut buf)).is_empty()
}

struct RtfExtractor {
    limit: usize,
    stack: Vec<(usize, bool)>,
    out: String,
    out_chars: usize,
    total_chars: usize,
    last_non_ws_chars: usize,
    last_non_ws_byte_len: usize,
    seen_non_ws: bool,
    nl_run: u8,
    truncated: bool,
    ucskip: usize,
    curskip: usize,
    ignorable: bool,
}

impl RtfExtractor {
    const DESTINATIONS: &'static [&'static str] = &[
        "fonttbl",
        "colortbl",
        "datastore",
        "themedata",
        "stylesheet",
        "info",
        "pict",
        "object",
        "header",
        "footer",
        "fldinst",
    ];

    fn new(limit: usize) -> Self {
        Self {
            limit,
            stack: Vec::new(),
            out: String::new(),
            out_chars: 0,
            total_chars: 0,
            last_non_ws_chars: 0,
            last_non_ws_byte_len: 0,
            seen_non_ws: false,
            nl_run: 0,
            truncated: false,
            ucskip: 1,
            curskip: 0,
            ignorable: false,
        }
    }

    fn push_char(&mut self, ch: char) {
        if self.truncated {
            return;
        }
        let ws = is_py_ws(ch);
        if !self.seen_non_ws {
            if ws {
                return;
            }
            self.seen_non_ws = true;
        }
        if ch == '\n' {
            if self.nl_run >= 2 {
                return;
            }
            self.nl_run += 1;
        } else {
            self.nl_run = 0;
        }
        self.total_chars = self.total_chars.saturating_add(1);
        if self.out_chars < self.limit {
            self.out.push(ch);
            self.out_chars += 1;
        }
        if !ws {
            self.last_non_ws_chars = self.total_chars;
            self.last_non_ws_byte_len = self.out.len();
            if self.last_non_ws_chars > self.limit {
                self.truncated = true;
            }
        }
    }

    fn feed(&mut self, raw: &[u8], eof: bool) -> usize {
        let mut i = 0usize;
        let len = raw.len();
        let min_avail = if eof { 1 } else { RTF_MAX_TOKEN_BYTES };
        while !self.truncated && len.saturating_sub(i) >= min_avail {
            let b = raw[i];
            if b == b'{' {
                self.stack.push((self.ucskip, self.ignorable));
                i += 1;
                continue;
            }
            if b == b'}' {
                if let Some((u, ig)) = self.stack.pop() {
                    self.ucskip = u;
                    self.ignorable = ig;
                }
                i += 1;
                continue;
            }
            if b == b'\r' || b == b'\n' {
                while i < len && (raw[i] == b'\r' || raw[i] == b'\n') {
                    i += 1;
                }
                continue;
            }
            if b == b'\\' && i + 1 < len {
                let next = raw[i + 1];
                // Control word: \\([a-zA-Z]{1,32})(-?\d{1,10})?[ ]?
                if next.is_ascii_alphabetic() {
                    let w_start = i + 1;
                    let mut p = w_start;
                    while p < len
                        && p - w_start < RTF_MAX_CONTROL_WORD_BYTES
                        && raw[p].is_ascii_alphabetic()
                    {
                        p += 1;
                    }
                    let word = std::str::from_utf8(&raw[w_start..p]).unwrap_or("");
                    let lowered = word.to_ascii_lowercase();

                    // Optional numeric argument (-?\d{1,10})
                    let mut arg: Option<i64> = None;
                    let num_start = p;
                    if p < len && raw[p] == b'-' {
                        if p + 1 < len && raw[p + 1].is_ascii_digit() {
                            p += 1;
                            let d_start = p;
                            while p < len
                                && p - d_start < RTF_MAX_CONTROL_ARG_BYTES
                                && raw[p].is_ascii_digit()
                            {
                                p += 1;
                            }
                            arg = std::str::from_utf8(&raw[num_start..p])
                                .ok()
                                .and_then(|s| s.parse::<i64>().ok());
                        }
                    } else if p < len && raw[p].is_ascii_digit() {
                        let d_start = p;
                        while p < len
                            && p - d_start < RTF_MAX_CONTROL_ARG_BYTES
                            && raw[p].is_ascii_digit()
                        {
                            p += 1;
                        }
                        arg = std::str::from_utf8(&raw[d_start..p])
                            .ok()
                            .and_then(|s| s.parse::<i64>().ok());
                    }
                    // Optional single space delimiter
                    if p < len && raw[p] == b' ' {
                        p += 1;
                    }
                    i = p;

                    if Self::DESTINATIONS.contains(&lowered.as_str()) {
                        self.ignorable = true;
                    } else if lowered == "uc" {
                        if let Some(v) = arg {
                            self.ucskip = v.max(0) as usize;
                        }
                    } else if lowered == "u" && !self.ignorable {
                        if let Some(v) = arg {
                            let cp = if v < 0 { v + 65536 } else { v };
                            if let Some(ch) = u32::try_from(cp).ok().and_then(char::from_u32) {
                                self.push_char(ch);
                            }
                            self.curskip = self.ucskip;
                        }
                    } else if (lowered == "par" || lowered == "line") && !self.ignorable {
                        self.push_char('\n');
                    } else if lowered == "tab" && !self.ignorable {
                        self.push_char('\t');
                    }
                    continue;
                }

                // Hex escape: \\'([0-9a-fA-F]{2})
                if next == b'\''
                    && i + 3 < len
                    && raw[i + 2].is_ascii_hexdigit()
                    && raw[i + 3].is_ascii_hexdigit()
                {
                    let hex_str = std::str::from_utf8(&raw[i + 2..i + 4]).unwrap_or("00");
                    let byte = u8::from_str_radix(hex_str, 16).unwrap_or(0);
                    i += 4;
                    if !self.ignorable {
                        if self.curskip > 0 {
                            self.curskip -= 1;
                        } else {
                            self.push_char(decode_cp1252_byte(byte));
                        }
                    }
                    continue;
                }

                // Control symbol: \\([^a-zA-Z])
                let sym = char::from(next);
                i += 2;
                if sym == '*' {
                    self.ignorable = true;
                } else if !self.ignorable && matches!(sym, '{' | '}' | '\\') {
                    self.push_char(sym);
                } else if !self.ignorable && sym == '~' {
                    self.push_char(' ');
                }
                continue;
            }

            // Plain Latin-1 character
            let ch = char::from(b);
            i += 1;
            if self.ignorable {
                continue;
            }
            if self.curskip > 0 {
                self.curskip -= 1;
            } else {
                self.push_char(ch);
            }
        }
        i
    }

    fn finish(mut self) -> Value {
        let mut warnings: Vec<String> = Vec::new();
        if self.truncated {
            warnings.push(format!(
                "Text was truncated to {} characters",
                format_commas(self.limit as u64)
            ));
        } else {
            self.out.truncate(self.last_non_ws_byte_len);
        }
        json!({
            "text": self.out,
            "kind": ".rtf",
            "method": "rtf-local",
            "warnings": warnings,
            "pages": 0,
        })
    }
}

pub(super) fn extract_rtf_bytes(raw: &[u8], limit: usize) -> Value {
    let mut extractor = RtfExtractor::new(limit);
    extractor.feed(raw, true);
    extractor.finish()
}

/// Stream RTF bytes in fixed-size chunks, stopping as soon as more than `limit`
/// trimmed, newline-collapsed output characters are confirmed (or EOF is reached).
fn extract_rtf_reader<R: Read>(src: &mut R, limit: usize) -> std::io::Result<Value> {
    let mut extractor = RtfExtractor::new(limit);
    let mut buf: Vec<u8> = Vec::new();
    let mut scratch = [0u8; STREAM_READ_CHUNK_BYTES];
    let mut eof = false;
    loop {
        while !eof && buf.len() < RTF_MAX_TOKEN_BYTES {
            match src.read(&mut scratch) {
                Ok(0) => eof = true,
                Ok(n) => buf.extend_from_slice(&scratch[..n]),
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            }
        }
        let consumed = extractor.feed(&buf, eof);
        buf.drain(..consumed);
        if extractor.truncated || eof {
            break;
        }
    }
    Ok(extractor.finish())
}

fn parse_limit(payload: &Value) -> usize {
    match payload.get("limit").and_then(Value::as_u64) {
        Some(v) => usize::try_from(v).unwrap_or(usize::MAX),
        None => usize::MAX,
    }
}

/// RPC: `knowledge_extract_rtf`
pub fn op_extract_rtf(payload: &Value) -> StudioResult<Value> {
    let mut src = open_payload_source(payload, "path", "bytes_b64")?;
    let limit = parse_limit(payload);
    extract_rtf_reader(&mut src, limit)
        .map_err(|e| StudioError::os_error(format!("failed to read RTF payload: {e}")))
}

/// Extract the main Word story from a DOCX package using the caller's XML byte budget.
pub fn extract_word_document_text<R: Read + Seek>(
    source: R,
    max_xml_bytes: u64,
) -> StudioResult<String> {
    let invalid = |detail: &str| {
        StudioError::knowledge_ingest_error(format!("Invalid Word document: {detail}"))
    };
    let mut zip = ZipReader::open(source, None, None).map_err(|error| invalid(&error))?;
    let xml = zip
        .read_member_by_name("word/document.xml", Some(max_xml_bytes))
        .map_err(|error| invalid(&error))?
        .ok_or_else(|| invalid("main document part missing"))?;
    let root = parse_xml_bytes(&xml).map_err(|error| invalid(&error))?;
    if root.local_name != "document" {
        return Err(invalid("unexpected main document part"));
    }
    let prefix = root.raw_name.strip_suffix("document").unwrap_or_default();
    let word_name = |element: &XmlElement| {
        element.raw_name.strip_prefix(prefix) == Some(element.local_name.as_str())
    };
    let body = root
        .children
        .iter()
        .find_map(|node| match node {
            XmlNode::Element(element) if element.local_name == "body" && word_name(element) => {
                Some(element)
            }
            _ => None,
        })
        .ok_or_else(|| invalid("document body missing"))?;

    enum Visit<'a> {
        Element(&'a XmlElement),
        EndParagraph,
    }
    let mut text = String::new();
    let mut pending = vec![Visit::Element(body)];
    while let Some(visit) = pending.pop() {
        let Visit::Element(element) = visit else {
            text.push('\n');
            continue;
        };
        if word_name(element) {
            match element.local_name.as_str() {
                "t" => {
                    text.push_str(&element.itertext());
                    continue;
                }
                "tab" => text.push('\t'),
                "br" | "cr" => text.push('\n'),
                "p" => pending.push(Visit::EndParagraph),
                "del" | "moveFrom" => continue,
                _ => {}
            }
        }
        pending.extend(
            element
                .children
                .iter()
                .rev()
                .filter_map(|child| match child {
                    XmlNode::Element(child) => Some(Visit::Element(child)),
                    XmlNode::Text(_) => None,
                }),
        );
    }
    Ok(py_trim(&text).to_owned())
}

fn collapse_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// RPC: `knowledge_open_document_text`
pub fn op_open_document_text(payload: &Value) -> StudioResult<Value> {
    let kind = payload
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or(".odt");
    let limit = parse_limit(payload);
    let mut src = open_payload_source(payload, "path", "bytes_b64")?;

    let content_bytes = {
        let mut zip = ZipReader::open(&mut src, None, None).map_err(|e| {
            StudioError::knowledge_ingest_error(format!("Invalid OpenDocument content: {e}"))
        })?;
        match zip.read_member_by_name("content.xml", None) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => {
                return Err(StudioError::knowledge_ingest_error(
                    "Invalid OpenDocument content: 'There is no item named content.xml in the archive'",
                ));
            }
            Err(e) => {
                return Err(StudioError::knowledge_ingest_error(format!(
                    "Invalid OpenDocument content: {e}"
                )));
            }
        }
    };

    let root = parse_xml_bytes(&content_bytes).map_err(|e| {
        StudioError::knowledge_ingest_error(format!("Invalid OpenDocument content: {e}"))
    })?;

    let mut parts: Vec<String> = Vec::new();
    let mut total_chars: usize = 0;
    let mut warnings: Vec<String> = Vec::new();

    let repeated =
        |elem: &XmlElement, local_name: &str, cap: usize, warnings: &mut Vec<String>| -> usize {
            let raw_attr = elem.attr(local_name);
            let parsed = if raw_attr.is_empty() {
                1i64
            } else {
                match raw_attr.trim().parse::<i64>() {
                    Ok(v) => v.max(1),
                    Err(_) => return 1,
                }
            };
            if (parsed as u64) > (cap as u64) {
                warnings.push(format!(
                    "OpenDocument {local_name} was capped at {}",
                    format_commas(cap as u64)
                ));
                cap
            } else {
                parsed as usize
            }
        };

    let odf_cell_text = |cell: &XmlElement| -> String {
        let value = collapse_ws(&cell.itertext());
        if !value.is_empty() {
            return value;
        }
        for fallback in [
            "string-value",
            "date-value",
            "time-value",
            "boolean-value",
            "value",
        ] {
            let v = py_trim(cell.attr(fallback));
            if !v.is_empty() {
                return v.to_owned();
            }
        }
        String::new()
    };

    fn append_odf_part(parts: &mut Vec<String>, total_chars: &mut usize, value: &str) {
        let trimmed = py_trim(value);
        if !trimmed.is_empty() && parts.last().map(String::as_str) != Some(trimmed) {
            *total_chars = total_chars.saturating_add(trimmed.chars().count() + 1);
            parts.push(trimmed.to_owned());
        }
    }

    // Iterative pre-order walk mirroring Python's `walk(root)`.
    let mut stack: Vec<&XmlElement> = vec![&root];
    while let Some(elem) = stack.pop() {
        if total_chars >= limit {
            break;
        }
        match elem.local_name.as_str() {
            "table" => {
                let mut rows: Vec<Vec<String>> = Vec::new();
                for descendant in elem.iter_elements() {
                    if descendant.local_name != "table-row" {
                        continue;
                    }
                    let mut cells: Vec<String> = Vec::new();
                    for child_node in &descendant.children {
                        let XmlNode::Element(child) = child_node else {
                            continue;
                        };
                        if child.local_name != "table-cell"
                            && child.local_name != "covered-table-cell"
                        {
                            continue;
                        }
                        let cell = if child.local_name == "table-cell" {
                            odf_cell_text(child)
                        } else {
                            String::new()
                        };
                        let rem = 256usize.saturating_sub(cells.len());
                        let cell_count =
                            repeated(child, "number-columns-repeated", rem, &mut warnings);
                        for _ in 0..cell_count {
                            cells.push(cell.clone());
                        }
                        if cells.len() >= 256 {
                            break;
                        }
                    }
                    if cells.iter().any(|c| !c.is_empty()) {
                        let row_count =
                            repeated(descendant, "number-rows-repeated", 1000, &mut warnings);
                        let add_count = row_count.min(20_000usize.saturating_sub(rows.len()));
                        for _ in 0..add_count {
                            rows.push(cells.clone());
                        }
                    }
                    if rows.len() >= 20_000 {
                        warnings
                            .push("OpenDocument table was capped at 20,000 populated rows".into());
                        break;
                    }
                }
                let table_name = py_trim(elem.attr("name"));
                if !table_name.is_empty() {
                    append_odf_part(
                        &mut parts,
                        &mut total_chars,
                        &format!("## Table: {table_name}"),
                    );
                }
                let rendered = render_markdown_table(&rows, "Table context");
                append_odf_part(&mut parts, &mut total_chars, &rendered);
            }
            "h" | "p" | "list-item" => {
                let mut text = collapse_ws(&elem.itertext());
                if elem.local_name == "h" && !text.is_empty() {
                    text = format!("## {text}");
                } else if elem.local_name == "list-item" && !text.is_empty() {
                    text = format!("- {text}");
                }
                append_odf_part(&mut parts, &mut total_chars, &text);
            }
            _ => {
                for child_node in elem.children.iter().rev() {
                    if let XmlNode::Element(child) = child_node {
                        stack.push(child);
                    }
                }
            }
        }
    }

    let joined = parts.join("\n");
    let joined_chars = joined.chars().count();
    let text = py_trim(char_prefix(&joined, limit)).to_owned();
    if joined_chars > limit {
        warnings.push(format!(
            "Text was truncated to {} characters",
            format_commas(limit as u64)
        ));
    }

    Ok(json!({
        "text": text,
        "kind": kind,
        "method": "opendocument-local",
        "warnings": warnings,
        "pages": 0,
    }))
}

fn decode_utf32(raw: &[u8], little_endian: bool) -> Option<String> {
    if raw.len() % 4 != 0 {
        return None;
    }
    let mut out = String::with_capacity(raw.len() / 4);
    for chunk in raw.chunks_exact(4) {
        let cp = if little_endian {
            u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]])
        } else {
            u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]])
        };
        let ch = char::from_u32(cp)?;
        out.push(ch);
    }
    Some(out)
}

fn decode_utf16_strict(raw: &[u8], little_endian: bool) -> Option<String> {
    if raw.len() % 2 != 0 {
        return None;
    }
    let u16s: Vec<u16> = raw
        .chunks_exact(2)
        .map(|c| {
            if little_endian {
                u16::from_le_bytes([c[0], c[1]])
            } else {
                u16::from_be_bytes([c[0], c[1]])
            }
        })
        .collect();
    String::from_utf16(&u16s).ok()
}

/// BOM-aware multi-encoding decoder mirroring `packages/tofu-core-utils/src`.
pub fn decode_plaintext_bytes(raw: &[u8], limit: usize) -> (String, Vec<String>) {
    let mut warnings: Vec<String> = Vec::new();
    let mut decoded: Option<String> = None;

    if raw.starts_with(b"\xff\xfe\x00\x00") {
        decoded = decode_utf32(&raw[4..], true);
    } else if raw.starts_with(b"\x00\x00\xfe\xff") {
        decoded = decode_utf32(&raw[4..], false);
    } else if raw.starts_with(b"\xff\xfe") {
        decoded = decode_utf16_strict(&raw[2..], true);
    } else if raw.starts_with(b"\xfe\xff") {
        decoded = decode_utf16_strict(&raw[2..], false);
    }

    if decoded.is_none() {
        let stripped = raw.strip_prefix(b"\xef\xbb\xbf").unwrap_or(raw);
        if let Ok(s) = std::str::from_utf8(stripped) {
            decoded = Some(s.to_owned());
        }
    }
    if decoded.is_none() {
        let (cow, had_errors) = encoding_rs::GB18030.decode_without_bom_handling(raw);
        if !had_errors {
            decoded = Some(cow.into_owned());
        }
    }
    if decoded.is_none() {
        let (cow, had_errors) = encoding_rs::GBK.decode_without_bom_handling(raw);
        if !had_errors {
            decoded = Some(cow.into_owned());
        }
    }
    if decoded.is_none() {
        // Latin-1 fallback (lossless byte-to-codepoint).
        decoded = Some(raw.iter().map(|&b| char::from(b)).collect());
        warnings.push("Encoding was uncertain; decoded as latin-1".into());
    }

    let mut text = decoded.unwrap_or_default();
    let total_chars = text.chars().count();
    if total_chars > limit {
        text = char_prefix(&text, limit).to_owned();
        warnings.push(format!(
            "Text truncated (kept {} of {} chars; char limit {})",
            format_commas(limit as u64),
            format_commas(total_chars as u64),
            format_commas(limit as u64)
        ));
    }
    (text, warnings)
}

/// Sniff CSV/TSV delimiter among `,`, `;`, `\t`, `|` mirroring `csv.Sniffer`.
fn sniff_delimiter(sample: &str) -> Option<char> {
    let lines: Vec<&str> = sample
        .split('\n')
        .map(|l| l.trim_end_matches('\r'))
        .filter(|l| !l.is_empty())
        .take(50)
        .collect();
    if lines.is_empty() {
        return None;
    }

    let candidates = [',', ';', '\t', '|'];
    let mut best: Option<(char, f64, usize, usize)> = None;

    for &delim in &candidates {
        let mut freq_counts: HashMap<usize, usize> = HashMap::new();
        let mut total_occ: usize = 0;
        for line in &lines {
            let mut in_quotes = false;
            let mut count = 0usize;
            for ch in line.chars() {
                if ch == '"' {
                    in_quotes = !in_quotes;
                } else if !in_quotes && ch == delim {
                    count += 1;
                }
            }
            if count > 0 {
                *freq_counts.entry(count).or_insert(0) += 1;
                total_occ += count;
            }
        }
        if freq_counts.is_empty() {
            continue;
        }
        // Mode frequency (frequency > 0 occurring on most lines).
        let (mode_freq, mode_lines) = freq_counts
            .into_iter()
            .max_by_key(|&(freq, line_cnt)| (line_cnt, freq))
            .unwrap_or((0, 0));
        if mode_freq == 0 {
            continue;
        }
        let consistency = mode_lines as f64 / lines.len() as f64;
        let is_better = match best {
            None => true,
            Some((_, b_cons, b_mode, b_occ)) => {
                (consistency > b_cons + 1e-9)
                    || ((consistency - b_cons).abs() <= 1e-9 && mode_freq > b_mode)
                    || ((consistency - b_cons).abs() <= 1e-9
                        && mode_freq == b_mode
                        && total_occ > b_occ)
            }
        };
        if is_better {
            best = Some((delim, consistency, mode_freq, total_occ));
        }
    }

    best.map(|(d, _, _, _)| d)
}

/// RFC-4180 CSV reader matching Python's `csv.reader(..., delimiter=delimiter)`.
fn parse_csv_rows(input: &str, delimiter: char) -> Vec<Vec<String>> {
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut row: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut in_quotes = false;
    let mut field_started = false;

    let chars: Vec<char> = input.chars().collect();
    let mut i = 0usize;
    let len = chars.len();

    while i < len {
        let ch = chars[i];
        if in_quotes {
            if ch == '"' {
                if i + 1 < len && chars[i + 1] == '"' {
                    field.push('"');
                    i += 2;
                } else {
                    in_quotes = false;
                    i += 1;
                }
            } else {
                field.push(ch);
                i += 1;
            }
        } else if ch == '"' && !field_started {
            in_quotes = true;
            field_started = true;
            i += 1;
        } else if ch == delimiter {
            row.push(std::mem::take(&mut field));
            field_started = false;
            i += 1;
        } else if ch == '\r' || ch == '\n' {
            if ch == '\r' && i + 1 < len && chars[i + 1] == '\n' {
                i += 2;
            } else {
                i += 1;
            }
            if field_started || !row.is_empty() {
                row.push(std::mem::take(&mut field));
                rows.push(std::mem::take(&mut row));
                field_started = false;
            } else {
                rows.push(Vec::new());
            }
        } else {
            field.push(ch);
            field_started = true;
            i += 1;
        }
    }

    if field_started || !row.is_empty() {
        row.push(field);
        rows.push(row);
    }

    rows
}

fn dedup_preserve_order(items: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        if seen.insert(item.clone()) {
            out.push(item);
        }
    }
    out
}

fn delimited_read_cap(limit: usize) -> Option<usize> {
    if limit == usize::MAX {
        return None;
    }
    // Two extra scalar slots keep at least `limit + 1` complete Unicode scalar
    // values even after trimming a split trailing multi-byte sequence, while
    // staying aligned to 4 bytes for UTF-32/UTF-16.
    limit
        .checked_add(2)
        .and_then(|chars| chars.checked_mul(MAX_PLAINTEXT_BYTES_PER_CHAR))
        .and_then(|body| body.checked_add(MAX_PLAINTEXT_BOM_BYTES))
}

fn trim_incomplete_trailing_sequence(raw: &mut Vec<u8>) {
    if raw.starts_with(b"\xff\xfe\x00\x00") || raw.starts_with(b"\x00\x00\xfe\xff") {
        let rem = (raw.len() - 4) % 4;
        raw.truncate(raw.len() - rem);
        return;
    }
    if raw.starts_with(b"\xff\xfe") || raw.starts_with(b"\xfe\xff") {
        let little_endian = raw.starts_with(b"\xff\xfe");
        let rem = (raw.len() - 2) % 2;
        raw.truncate(raw.len() - rem);
        if raw.len() >= 4 {
            let tail = &raw[raw.len() - 2..];
            let unit = if little_endian {
                u16::from_le_bytes([tail[0], tail[1]])
            } else {
                u16::from_be_bytes([tail[0], tail[1]])
            };
            if (0xD800..=0xDBFF).contains(&unit) {
                raw.truncate(raw.len() - 2);
            }
        }
        return;
    }
    let bom = if raw.starts_with(b"\xef\xbb\xbf") {
        3
    } else {
        0
    };
    match std::str::from_utf8(&raw[bom..]) {
        Ok(_) => return,
        Err(err) if err.error_len().is_none() => {
            raw.truncate(bom + err.valid_up_to());
            return;
        }
        Err(_) => {}
    }
    for encoding in [encoding_rs::GB18030, encoding_rs::GBK] {
        let (_, had_errors) = encoding.decode_without_bom_handling(raw);
        if !had_errors {
            return;
        }
        for trim in 1..MAX_PLAINTEXT_BYTES_PER_CHAR.min(raw.len()) {
            let candidate_len = raw.len() - trim;
            let (_, candidate_errors) = encoding.decode_without_bom_handling(&raw[..candidate_len]);
            if !candidate_errors {
                raw.truncate(candidate_len);
                return;
            }
        }
    }
}

fn read_bounded_delimited<R: Read>(src: &mut R, limit: usize) -> std::io::Result<Vec<u8>> {
    if let Some(cap) = delimited_read_cap(limit) {
        let mut raw = Vec::with_capacity(cap.min(STREAM_READ_CHUNK_BYTES));
        let probe_cap = (cap as u64).saturating_add(1);
        src.take(probe_cap).read_to_end(&mut raw)?;
        if raw.len() > cap {
            raw.truncate(cap);
            trim_incomplete_trailing_sequence(&mut raw);
        }
        Ok(raw)
    } else {
        let mut raw = Vec::new();
        src.read_to_end(&mut raw)?;
        Ok(raw)
    }
}

/// RPC: `knowledge_delimited_text`
pub fn op_delimited_text(payload: &Value) -> StudioResult<Value> {
    let kind = payload
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or(".csv");
    let limit = parse_limit(payload);
    let mut src = open_payload_source(payload, "path", "bytes_b64")?;
    let raw = read_bounded_delimited(&mut src, limit)
        .map_err(|e| StudioError::os_error(format!("failed to read delimited file: {e}")))?;

    Ok(delimited_text_bytes(&raw, kind, limit))
}

pub(super) fn delimited_text_bytes(raw: &[u8], kind: &str, limit: usize) -> Value {
    let (decoded, mut warnings) = decode_plaintext_bytes(raw, limit);
    let sample = char_prefix(&decoded, 65_536);
    let default_delim = if kind == ".tsv" { '\t' } else { ',' };
    let delimiter = match sniff_delimiter(sample) {
        Some(d) => d,
        None => {
            let label = if default_delim == '\t' {
                "tab".to_owned()
            } else {
                format!("'{default_delim}'")
            };
            warnings.push(format!("Could not infer delimiter; parsed as {label}"));
            default_delim
        }
    };

    let rows = parse_csv_rows(&decoded, delimiter);
    let mut blocks: Vec<Vec<Vec<String>>> = Vec::new();
    let mut current: Vec<Vec<String>> = Vec::new();
    for row in rows {
        if row.iter().any(|v| !py_trim(v).is_empty()) {
            current.push(row);
        } else if !current.is_empty() {
            blocks.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        blocks.push(current);
    }

    let mut rendered: Vec<String> = Vec::new();
    let multi = blocks.len() > 1;
    for (idx, block) in blocks.iter().enumerate() {
        if multi {
            rendered.push(format!("## Table block {}", idx + 1));
        }
        let table = render_markdown_table(block, "Table context");
        if !table.is_empty() {
            rendered.push(table);
        }
    }

    let joined = rendered.join("\n\n");
    let text = py_trim(char_prefix(&joined, limit)).to_owned();
    json!({
        "text": text,
        "kind": kind,
        "method": "delimited-table-local",
        "warnings": dedup_preserve_order(warnings),
        "pages": 1,
    })
}

fn page_sep_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\n\s*---\s*\n").expect("valid page sep regex"))
}

fn margin_edge_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[#>*\s-]+|[#>*\s-]+$").expect("valid margin edge regex"))
}

fn ws_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\s+").expect("valid ws regex"))
}

fn digits_only_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\d+$").expect("valid digits regex"))
}

fn canonical_margin(line: &str) -> String {
    let trimmed = margin_edge_re().replace_all(line, "");
    let stripped = trimmed.replace(['*', '_', '`'], "");
    let compact = ws_re().replace_all(&stripped, "");
    py_casefold(&compact)
}

/// Remove high-confidence repeated PDF headers/footers across `---` page breaks.
pub fn strip_repeated_pdf_margins(text: &str) -> String {
    let pages: Vec<&str> = page_sep_re().split(text).collect();
    if pages.len() < 3 {
        return text.to_owned();
    }

    let mut counts: HashMap<String, usize> = HashMap::new();
    let mut edge_keys: Vec<HashSet<String>> = Vec::with_capacity(pages.len());

    for page in &pages {
        let lines: Vec<&str> = py_splitlines(page)
            .into_iter()
            .filter(|l| !py_trim(l).is_empty())
            .collect();
        let mut keys: HashSet<String> = HashSet::new();
        let top_end = lines.len().min(3);
        let bot_start = lines.len().saturating_sub(3);
        for &line in lines[..top_end].iter().chain(lines[bot_start..].iter()) {
            let key = canonical_margin(line);
            let klen = key.chars().count();
            if (4..=120).contains(&klen)
                && !py_trim_start(line).starts_with('|')
                && !digits_only_re().is_match(&key)
            {
                keys.insert(key);
            }
        }
        for key in &keys {
            *counts.entry(key.clone()).or_insert(0) += 1;
        }
        edge_keys.push(keys);
    }

    let threshold = 3usize.max(pages.len().div_ceil(2));
    let repeated: HashSet<String> = counts
        .into_iter()
        .filter_map(|(k, c)| if c >= threshold { Some(k) } else { None })
        .collect();
    if repeated.is_empty() {
        return text.to_owned();
    }

    let mut cleaned_pages: Vec<String> = Vec::with_capacity(pages.len());
    for (page, keys) in pages.iter().zip(edge_keys.iter()) {
        let lines = py_splitlines(page);
        let nonblank: Vec<usize> = lines
            .iter()
            .enumerate()
            .filter_map(|(idx, l)| (!py_trim(l).is_empty()).then_some(idx))
            .collect();
        let top_end = nonblank.len().min(3);
        let bot_start = nonblank.len().saturating_sub(3);
        let edge_indexes: HashSet<usize> = nonblank[..top_end]
            .iter()
            .chain(nonblank[bot_start..].iter())
            .copied()
            .collect();

        let kept: Vec<&str> = lines
            .into_iter()
            .enumerate()
            .filter_map(|(idx, line)| {
                if edge_indexes.contains(&idx) {
                    let key = canonical_margin(line);
                    if repeated.contains(&key) && keys.contains(&key) {
                        return None;
                    }
                }
                Some(line)
            })
            .collect();
        let joined = kept.join("\n");
        let trimmed = py_trim(&joined).to_owned();
        if !trimmed.is_empty() {
            cleaned_pages.push(trimmed);
        }
    }

    cleaned_pages.join("\n\n---\n\n")
}

/// RPC: `knowledge_strip_repeated_pdf_margins`
pub fn op_strip_repeated_pdf_margins(payload: &Value) -> StudioResult<Value> {
    let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
    Ok(Value::String(strip_repeated_pdf_margins(text)))
}

fn posix_dirname(path: &str) -> &str {
    match path.rfind('/') {
        Some(0) => "/",
        Some(i) => &path[..i],
        None => "",
    }
}

fn posix_normpath(path: &str) -> String {
    if path.is_empty() {
        return ".".into();
    }
    let initial_slashes = if path.starts_with("//") && !path.starts_with("///") {
        2
    } else if path.starts_with('/') {
        1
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
        ".".into()
    } else {
        out
    }
}

fn posix_join(base: &str, href: &str) -> String {
    if href.starts_with('/') || base.is_empty() {
        href.to_owned()
    } else if base.ends_with('/') {
        format!("{base}{href}")
    } else {
        format!("{base}/{href}")
    }
}

/// RPC: `knowledge_epub_extract_chapters`
///
/// Streams the EPUB archive via `ZipReader`, parses `META-INF/container.xml` + OPF
/// manifest/spine (or falls back to archive HTML order), decodes each chapter, and returns
/// decoded chapter HTML strings + 1-based spine indices so Python invokes `_project_html`
/// preserving caller-owned `html_projector` call counts, lazy `html_text` imports, and
/// `KeyboardInterrupt` semantics.
pub fn op_epub_extract_chapters(payload: &Value) -> StudioResult<Value> {
    let limit = parse_limit(payload);
    let mut src = open_payload_source(payload, "path", "bytes_b64")?;
    let mut zip = ZipReader::open(&mut src, None, None)
        .map_err(|e| StudioError::knowledge_ingest_error(format!("Invalid EPUB package: {e}")))?;

    let namelist: Vec<String> = zip.entries.iter().map(|e| e.name.clone()).collect();
    let exact_names: HashSet<String> = namelist.iter().cloned().collect();
    let lower_to_exact: HashMap<String, String> = namelist
        .iter()
        .map(|n| (n.to_lowercase(), n.clone()))
        .collect();

    let mut warnings: Vec<String> = Vec::new();
    let mut chapters: Vec<String> = Vec::new();

    let spine_result: Result<(), String> = (|| {
        let container_name = lower_to_exact
            .get("meta-inf/container.xml")
            .ok_or_else(|| "missing container.xml".to_string())?;
        let container_bytes = zip
            .read_member_by_name(container_name, None)?
            .ok_or_else(|| "missing container.xml".to_string())?;
        let container = parse_xml_bytes(&container_bytes)?;
        let rootfile = container
            .iter_elements()
            .into_iter()
            .find(|e| e.local_name == "rootfile")
            .map(|e| e.attr("full-path").to_owned())
            .ok_or_else(|| "missing rootfile".to_string())?;
        let package_bytes = zip
            .read_member_by_name(&rootfile, None)?
            .ok_or_else(|| "missing OPF package".to_string())?;
        let package = parse_xml_bytes(&package_bytes)?;
        let mut manifest: HashMap<String, String> = HashMap::new();
        for elem in package.iter_elements() {
            if elem.local_name == "item" {
                manifest.insert(elem.attr("id").to_owned(), elem.attr("href").to_owned());
            }
        }
        let base = posix_dirname(&rootfile);
        for elem in package.iter_elements() {
            if elem.local_name != "itemref" {
                continue;
            }
            let idref = elem.attr("idref");
            if let Some(href) = manifest.get(idref) {
                if !href.is_empty() {
                    chapters.push(posix_normpath(&posix_join(base, href)));
                }
            }
        }
        Ok(())
    })();

    if spine_result.is_err() {
        warnings.push("EPUB spine metadata was incomplete; used archive order".into());
    }
    if chapters.is_empty() {
        chapters = namelist
            .iter()
            .filter(|n| {
                let low = n.to_lowercase();
                low.ends_with(".xhtml") || low.ends_with(".html") || low.ends_with(".htm")
            })
            .cloned()
            .collect();
    }

    let mut out_chapters: Vec<Value> = Vec::new();
    for (idx0, name) in chapters.into_iter().enumerate() {
        let index = idx0 + 1;
        if !exact_names.contains(&name) {
            continue;
        }
        let chapter_raw = zip
            .read_member_by_name(&name, None)
            .map_err(|e| StudioError::knowledge_ingest_error(format!("Invalid EPUB package: {e}")))?
            .ok_or_else(|| {
                StudioError::knowledge_ingest_error(format!("Invalid EPUB package: missing {name}"))
            })?;
        let (decoded, ch_warnings) = decode_plaintext_bytes(&chapter_raw, limit);
        out_chapters.push(json!({
            "index": index,
            "name": name,
            "html": decoded,
            "warnings": ch_warnings,
        }));
    }

    Ok(json!({
        "chapters": out_chapters,
        "warnings": warnings,
    }))
}

fn decode_html_entities_lenient(input: &str) -> String {
    if !input.contains('&') {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'&' {
            if let Some(rel) = input[i + 1..].find(';') {
                if rel <= 16 {
                    let ent = &input[i + 1..i + 1 + rel];
                    let resolved = match ent {
                        "amp" | "AMP" => Some("&".to_owned()),
                        "lt" | "LT" => Some("<".to_owned()),
                        "gt" | "GT" => Some(">".to_owned()),
                        "quot" | "QUOT" => Some("\"".to_owned()),
                        "apos" => Some("'".to_owned()),
                        "nbsp" => Some("\u{00A0}".to_owned()),
                        _ if ent.starts_with("#x") || ent.starts_with("#X") => {
                            u32::from_str_radix(&ent[2..], 16)
                                .ok()
                                .and_then(char::from_u32)
                                .map(|c| c.to_string())
                        }
                        _ if ent.starts_with('#') => ent[1..]
                            .parse::<u32>()
                            .ok()
                            .and_then(char::from_u32)
                            .map(|c| c.to_string()),
                        _ => None,
                    };
                    if let Some(s) = resolved {
                        out.push_str(&s);
                        i += rel + 2;
                        continue;
                    }
                }
            }
            out.push('&');
            i += 1;
        } else {
            let next = input[i..].find('&').map_or(bytes.len(), |p| i + p);
            out.push_str(&input[i..next]);
            i = next;
        }
    }
    out
}

fn html_trailing_ws_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[ \t]+\n").expect("valid html trailing ws regex"))
}

fn html_leading_ws_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\n[ \t]+").expect("valid html leading ws regex"))
}

fn html_multi_nl_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\n{3,}").expect("valid html multi nl regex"))
}

/// Pure-Rust HTML text fallback stripper mirroring Python `_TextParser` in `ingest`.
pub fn html_fallback_text(html: &str) -> String {
    let bytes = html.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut parts = String::new();
    let mut hidden: usize = 0;

    while i < len {
        if bytes[i] == b'<' {
            // Comment
            if html[i..].starts_with("<!--") {
                if let Some(end) = html[i + 4..].find("-->") {
                    i += 4 + end + 3;
                    continue;
                }
                break;
            }
            // Scan to matching '>' respecting quotes
            let mut j = i + 1;
            let mut in_quote: Option<u8> = None;
            while j < len {
                let b = bytes[j];
                if let Some(q) = in_quote {
                    if b == q {
                        in_quote = None;
                    }
                } else if b == b'"' || b == b'\'' {
                    in_quote = Some(b);
                } else if b == b'>' {
                    break;
                }
                j += 1;
            }
            if j >= len {
                break;
            }
            let inner = html[i + 1..j].trim();
            i = j + 1;
            if inner.is_empty() || inner.starts_with('!') || inner.starts_with('?') {
                continue;
            }
            let is_end = inner.starts_with('/');
            let name_part = if is_end {
                inner[1..].trim_start()
            } else {
                inner
            };
            let tag_end = name_part
                .find(|c: char| c.is_whitespace() || c == '/')
                .unwrap_or(name_part.len());
            let tag = name_part[..tag_end].to_ascii_lowercase();
            let is_hidden_tag =
                matches!(tag.as_str(), "script" | "style" | "template" | "noscript");
            if is_end {
                if is_hidden_tag {
                    hidden = hidden.saturating_sub(1);
                } else if matches!(tag.as_str(), "p" | "div" | "li" | "tr") {
                    parts.push('\n');
                }
            } else if is_hidden_tag {
                hidden += 1;
            } else if matches!(
                tag.as_str(),
                "p" | "br" | "div" | "li" | "tr" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6"
            ) {
                parts.push('\n');
            }
        } else {
            let next_lt = memchr::memchr(b'<', &bytes[i..]).map_or(len, |r| i + r);
            if hidden == 0 {
                parts.push_str(&decode_html_entities_lenient(&html[i..next_lt]));
            }
            i = next_lt;
        }
    }

    let s1 = html_trailing_ws_re().replace_all(&parts, "\n");
    let s2 = html_leading_ws_re().replace_all(&s1, "\n");
    let s3 = html_multi_nl_re().replace_all(&s2, "\n\n");
    py_trim(&s3).to_owned()
}

/// RPC: `knowledge_html_fallback_text`
pub fn op_html_fallback_text(payload: &Value) -> StudioResult<Value> {
    let html = payload.get("html").and_then(Value::as_str).unwrap_or("");
    Ok(Value::String(html_fallback_text(html)))
}

fn pdf_error_marker_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\[[^\]]*error[^\]]*\]").expect("valid pdf error regex"))
}

/// RPC: `knowledge_pdf_is_scanned`
pub fn op_pdf_is_scanned(payload: &Value) -> StudioResult<Value> {
    let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
    let pages = payload
        .get("pages")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(0) as usize;
    let stripped = pdf_error_marker_re().replace_all(text, "");
    let visible = py_trim(&stripped);
    let visible_len = visible.chars().count();
    let is_scanned = visible_len < 80usize.max(pages.saturating_mul(40));
    Ok(json!({
        "is_scanned": is_scanned,
        "visible_len": visible_len,
    }))
}

fn pdf_page_heading_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?m)^## Page (\d+)[ \t\r\f\v]*\n").expect("valid page heading regex")
    })
}

/// RPC: `knowledge_pdf_ocr_sections`
/// Splits `## Page N\n...` sections identically to Python's `re.finditer(r'^## Page (\d+)\s*\n(.*?)(?=^## Page \d+\s*\n|\Z)', ...)`.
pub fn op_pdf_ocr_sections(payload: &Value) -> StudioResult<Value> {
    let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
    let mut matches: Vec<(usize, usize, String)> = Vec::new();
    for caps in pdf_page_heading_re().captures_iter(text) {
        if let (Some(full), Some(num)) = (caps.get(0), caps.get(1)) {
            matches.push((full.start(), full.end(), num.as_str().to_owned()));
        }
    }
    let mut out = Map::new();
    for idx in 0..matches.len() {
        let (_, body_start, ref page_str) = matches[idx];
        let body_end = if idx + 1 < matches.len() {
            matches[idx + 1].0
        } else {
            text.len()
        };
        let body = py_trim(&text[body_start..body_end]);
        let truncated = char_prefix(body, 20_000).to_owned();
        if let Ok(page_num) = page_str.parse::<u64>() {
            out.insert(page_num.to_string(), Value::String(truncated));
        }
    }
    Ok(Value::Object(out))
}

/// RPC: `knowledge_ingest_finalize_doc_parser`
/// Validates fallback `lib.doc_parser.extract_document_text` result, computing
/// `method`, warnings, and raising `KnowledgeIngestError` when empty/failed.
pub fn op_finalize_doc_parser(payload: &Value) -> StudioResult<Value> {
    let kind = payload.get("kind").and_then(Value::as_str).unwrap_or("");
    let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
    let method_in = payload
        .get("method")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("text");
    let warnings: Vec<String> = payload
        .get("warnings")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|v| match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                })
                .collect()
        })
        .unwrap_or_default();
    let stage = payload
        .get("stage")
        .and_then(Value::as_str)
        .unwrap_or("pre_assets");

    if stage == "pre_assets" {
        let failed = matches!(method_in, "error" | "unavailable" | "unsupported")
            || (py_trim(text).is_empty() && kind != ".pptx");
        if failed {
            let detail = warnings.join("; ");
            return Err(StudioError::knowledge_ingest_error(if detail.is_empty() {
                "No searchable text could be extracted".to_owned()
            } else {
                detail
            }));
        }
        return Ok(json!({
            "extract_assets": matches!(kind, ".docx" | ".xlsx" | ".pptx"),
            "warnings": warnings,
            "method": method_in,
        }));
    }

    let has_assets = payload
        .get("has_assets")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let visual_warnings: Vec<String> = payload
        .get("visual_warnings")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|v| match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                })
                .collect()
        })
        .unwrap_or_default();
    let mut all_warnings = warnings;
    all_warnings.extend(visual_warnings);

    let mut method = method_in.to_owned();
    if py_trim(text).is_empty() {
        if !has_assets {
            let detail = all_warnings.join("; ");
            return Err(StudioError::knowledge_ingest_error(if detail.is_empty() {
                "No searchable text or visuals could be extracted".to_owned()
            } else {
                detail
            }));
        }
        method = "pptx-visual-local".into();
    }
    let pages = payload
        .get("total_pages")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    Ok(json!({
        "text": text,
        "kind": kind,
        "method": method,
        "warnings": all_warnings,
        "pages": pages,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rtf_unicode_and_paragraph() {
        let rtf = br"{\rtf1\ansi Policy: submit in \u19971? days.\par Owner: Alice}";
        let res = extract_rtf_bytes(rtf, 10_000);
        assert_eq!(res["text"], "Policy: submit in 七 days.\nOwner: Alice");
        assert_eq!(res["method"], "rtf-local");
    }

    #[test]
    fn test_strip_repeated_pdf_margins() {
        let text = "# Shared onboarding guide\nPage one unique printer setup\nConfidential internal use\n\n---\n\n\
            # Shared onboarding guide\nPage two unique Zoom setup\nConfidential internal use\n\n---\n\n\
            # Shared onboarding guide\nPage three unique mailbox setup\nConfidential internal use";
        let cleaned = strip_repeated_pdf_margins(text);
        assert!(!cleaned.contains("Shared onboarding guide"));
        assert!(!cleaned.contains("Confidential internal use"));
        assert!(cleaned.contains("printer setup"));
        assert!(cleaned.contains("Zoom setup"));
        assert!(cleaned.contains("mailbox setup"));
        assert_eq!(cleaned.matches("---").count(), 2);
    }

    #[test]
    fn test_html_fallback_stripper() {
        let out = html_fallback_text("<p>kept</p><script>hidden</script><p>tail</p>");
        assert_eq!(out, "kept\n\ntail");
    }

    #[test]
    fn test_semicolon_csv_with_preamble() {
        let csv = "Q3 onboarding inventory;;\nGenerated for Beijing;;\nEmployee;Required software;Owner\nAlice;Zoom;IT Service Desk\nBob;Printer driver;Workplace Support\n";
        let b64 =
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, csv.as_bytes());
        let res =
            op_delimited_text(&json!({"bytes_b64": b64, "kind": ".csv", "limit": 100000})).unwrap();
        let text = res["text"].as_str().unwrap();
        assert!(text.contains("Table context: Q3 onboarding inventory"));
        assert!(text.contains("| Employee | Required software | Owner |"));
        assert!(text.contains("| Alice | Zoom | IT Service Desk |"));
    }

    #[test]
    fn test_pdf_ocr_sections() {
        let text = "## Page 1\n\nAlpha\n## Page 2\n\nBeta\nLine 2";
        let res = op_pdf_ocr_sections(&json!({"text": text})).unwrap();
        assert_eq!(res["1"], "Alpha");
        assert_eq!(res["2"], "Beta\nLine 2");
    }

    #[test]
    fn test_detect_document_kind_formats_and_malformed_rejections() {
        use crate::zip_util::test_zip::{build_zip, SpecEntry};
        use std::io::Cursor;

        // PDF & image magic bytes override misleading filenames
        assert_eq!(
            detect_document_kind(
                "report.unknown",
                &mut Cursor::new(b"%PDF-1.7\n...".to_vec())
            )
            .unwrap(),
            ".pdf"
        );
        assert_eq!(
            detect_document_kind(
                "blob",
                &mut Cursor::new(b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR".to_vec())
            )
            .unwrap(),
            ".png"
        );

        // Office ZIP containers (DOCX, XLSX, PPTX, ODT, EPUB)
        let docx = build_zip(&[SpecEntry::stored("word/document.xml", b"<w:document/>")]);
        assert_eq!(
            detect_document_kind("noext", &mut Cursor::new(docx)).unwrap(),
            ".docx"
        );
        let xlsx = build_zip(&[SpecEntry::stored("xl/workbook.xml", b"<workbook/>")]);
        assert_eq!(
            detect_document_kind("sheet", &mut Cursor::new(xlsx)).unwrap(),
            ".xlsx"
        );
        let pptx = build_zip(&[SpecEntry::stored(
            "ppt/presentation.xml",
            b"<p:presentation/>",
        )]);
        assert_eq!(
            detect_document_kind("deck", &mut Cursor::new(pptx)).unwrap(),
            ".pptx"
        );
        let odt = build_zip(&[SpecEntry::stored(
            "mimetype",
            b"application/vnd.oasis.opendocument.text",
        )]);
        assert_eq!(
            detect_document_kind("doc", &mut Cursor::new(odt)).unwrap(),
            ".odt"
        );
        let epub = build_zip(&[SpecEntry::stored("META-INF/container.xml", b"<container/>")]);
        assert_eq!(
            detect_document_kind("book", &mut Cursor::new(epub)).unwrap(),
            ".epub"
        );

        // Generic ZIP is rejected as not a knowledge document
        let plain_zip = build_zip(&[SpecEntry::stored("hello.txt", b"hi")]);
        let zip_err = detect_document_kind("archive.zip", &mut Cursor::new(plain_zip)).unwrap_err();
        assert_eq!(zip_err.error_type, "KnowledgeIngestError");
        assert_eq!(zip_err.message, "ZIP archives are not knowledge documents");

        // Corrupt ZIP (local header magic, no EOCD) rejected
        let corrupt_zip =
            detect_document_kind("bad.docx", &mut Cursor::new(b"PK\x03\x04broken".to_vec()))
                .unwrap_err();
        assert_eq!(corrupt_zip.error_type, "KnowledgeIngestError");
        assert!(corrupt_zip.message.contains("Invalid ZIP/Office container"));

        // OLE2 magic with known ext vs unrecognized truncated OLE2
        let mut ole = Vec::from(OLE_MAGIC);
        ole.resize(512, 0);
        assert_eq!(
            detect_document_kind("legacy.doc", &mut Cursor::new(ole.clone())).unwrap(),
            ".doc"
        );
        let bad_ole = detect_document_kind("mystery.bin", &mut Cursor::new(ole)).unwrap_err();
        assert_eq!(bad_ole.message, "Unrecognized legacy Office document");

        // BOM + RTF + empty + binary rejection
        assert_eq!(
            detect_document_kind(
                "notes.md",
                &mut Cursor::new(b"\xef\xbb\xbf# Title".to_vec())
            )
            .unwrap(),
            ".md"
        );
        assert_eq!(
            detect_document_kind("doc.bin", &mut Cursor::new(b"  \n{\\rtf1 hello}".to_vec()))
                .unwrap(),
            ".rtf"
        );
        assert_eq!(
            detect_document_kind("empty.bin", &mut Cursor::new(Vec::<u8>::new()))
                .unwrap_err()
                .message,
            "Empty file"
        );
        let bin_err =
            detect_document_kind("blob.exe", &mut Cursor::new(vec![0u8; 64])).unwrap_err();
        assert_eq!(bin_err.message, "Unsupported or binary file type: .exe");
    }

    #[test]
    fn test_extract_word_document_text_valid_and_malformed() {
        use crate::zip_util::test_zip::{build_zip, SpecEntry};
        use std::io::Cursor;

        let xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>
    <w:p>
      <w:r><w:t>Hello</w:t><w:tab/><w:t>World</w:t></w:r>
      <w:del><w:r><w:t>DELETED</w:t></w:r></w:del>
      <w:moveFrom><w:r><w:t>MOVED</w:t></w:r></w:moveFrom>
    </w:p>
    <w:p>
      <w:r><w:t>Line 1</w:t><w:br/><w:t>Line 2</w:t></w:r>
    </w:p>
  </w:body>
</w:document>"#;
        let docx = build_zip(&[SpecEntry::deflated("word/document.xml", xml)]);
        let text = extract_word_document_text(Cursor::new(&docx), 64 * 1024).unwrap();
        assert_eq!(text, "Hello\tWorld\nLine 1\nLine 2");

        // Budget exceeded
        let budget_err = extract_word_document_text(Cursor::new(&docx), 16).unwrap_err();
        assert!(budget_err.message.contains("exceeds byte budget"));

        // Missing word/document.xml
        let no_doc = build_zip(&[SpecEntry::stored("other.xml", b"<a/>")]);
        assert_eq!(
            extract_word_document_text(Cursor::new(&no_doc), 4096)
                .unwrap_err()
                .message,
            "Invalid Word document: main document part missing"
        );

        // Unexpected root element
        let wrong_root = build_zip(&[SpecEntry::stored("word/document.xml", b"<workbook/>")]);
        assert_eq!(
            extract_word_document_text(Cursor::new(&wrong_root), 4096)
                .unwrap_err()
                .message,
            "Invalid Word document: unexpected main document part"
        );

        // Missing body element
        let no_body = build_zip(&[SpecEntry::stored("word/document.xml", b"<w:document/>")]);
        assert_eq!(
            extract_word_document_text(Cursor::new(&no_body), 4096)
                .unwrap_err()
                .message,
            "Invalid Word document: document body missing"
        );
    }

    #[test]
    fn test_open_document_and_epub_extraction_and_malformed_fallbacks() {
        use crate::zip_util::test_zip::{build_zip, SpecEntry};
        use base64::Engine as _;

        // ODT with heading, list item, table with attribute value fallback & column repeat cap
        let content_xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0"
                         xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0"
                         xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0">
  <office:body>
    <office:text>
      <text:h>Overview</text:h>
      <text:p>Intro paragraph</text:p>
      <text:list-item><text:p>Item one</text:p></text:list-item>
      <table:table table:name="Metrics">
        <table:table-row>
          <table:table-cell><text:p>Metric</text:p></table:table-cell>
          <table:table-cell office:value="42"/>
        </table:table-row>
        <table:table-row>
          <table:table-cell table:number-columns-repeated="500"><text:p>Val</text:p></table:table-cell>
        </table:table-row>
      </table:table>
    </office:text>
  </office:body>
</office:document-content>"#;
        let odt_bytes = build_zip(&[SpecEntry::deflated("content.xml", content_xml)]);
        let odt_b64 = base64::engine::general_purpose::STANDARD.encode(&odt_bytes);
        let odt_res = op_open_document_text(&json!({
            "bytes_b64": odt_b64,
            "kind": ".odt",
            "limit": 100_000,
        }))
        .unwrap();
        let odt_text = odt_res["text"].as_str().unwrap();
        assert!(odt_text.contains("## Overview"));
        assert!(odt_text.contains("Intro paragraph"));
        assert!(odt_text.contains("- Item one"));
        assert!(odt_text.contains("## Table: Metrics"));
        assert!(odt_text.contains("42"));
        assert!(odt_res["warnings"].as_array().unwrap().iter().any(|w| w
            .as_str()
            .unwrap()
            .contains("number-columns-repeated was capped")));

        // ODT missing content.xml
        let empty_odt = build_zip(&[SpecEntry::stored(
            "mimetype",
            b"application/vnd.oasis.opendocument.text",
        )]);
        let empty_b64 = base64::engine::general_purpose::STANDARD.encode(&empty_odt);
        let err = op_open_document_text(&json!({"bytes_b64": empty_b64})).unwrap_err();
        assert!(err.message.contains("no item named content.xml"));

        // EPUB with explicit spine order (ch2 before ch1)
        let container_xml = br#"<container><rootfiles><rootfile full-path="OEBPS/content.opf"/></rootfiles></container>"#;
        let opf_xml = br#"<package>
          <manifest>
            <item id="c1" href="ch1.xhtml"/>
            <item id="c2" href="sub/../ch2.xhtml"/>
          </manifest>
          <spine>
            <itemref idref="c2"/>
            <itemref idref="c1"/>
          </spine>
        </package>"#;
        let epub = build_zip(&[
            SpecEntry::stored("META-INF/container.xml", container_xml),
            SpecEntry::stored("OEBPS/content.opf", opf_xml),
            SpecEntry::stored("OEBPS/ch1.xhtml", b"<p>First file</p>"),
            SpecEntry::stored("OEBPS/ch2.xhtml", b"<p>Spine first</p>"),
        ]);
        let epub_b64 = base64::engine::general_purpose::STANDARD.encode(&epub);
        let epub_res =
            op_epub_extract_chapters(&json!({"bytes_b64": epub_b64, "limit": 10_000})).unwrap();
        assert_eq!(epub_res["warnings"].as_array().unwrap().len(), 0);
        let chs = epub_res["chapters"].as_array().unwrap();
        assert_eq!(chs.len(), 2);
        assert_eq!(chs[0]["name"], "OEBPS/ch2.xhtml");
        assert_eq!(chs[0]["index"], 1);
        assert_eq!(chs[1]["name"], "OEBPS/ch1.xhtml");

        // EPUB without container.xml falls back to archive HTML order with warning
        let fallback_epub = build_zip(&[SpecEntry::stored("chap.html", b"<p>Fallback</p>")]);
        let fb_b64 = base64::engine::general_purpose::STANDARD.encode(&fallback_epub);
        let fb_res =
            op_epub_extract_chapters(&json!({"bytes_b64": fb_b64, "limit": 10_000})).unwrap();
        assert_eq!(
            fb_res["warnings"][0],
            "EPUB spine metadata was incomplete; used archive order"
        );
        assert_eq!(fb_res["chapters"][0]["name"], "chap.html");
    }

    #[test]
    fn test_rtf_encodings_csv_html_pdf_scanned_and_finalize_doc_parser() {
        // RTF: ignorable destinations, negative \u, cp1252 hex, escaped braces, truncation warning
        let rtf = br"{\rtf1{\fonttbl{Arial}}{\*\ignoreme secret}Hi\tab\{a\}\~b \'80 \'81 \u-25000? trailing}";
        let rtf_full = extract_rtf_bytes(rtf, 100);
        assert_eq!(
            rtf_full["text"],
            "Hi\t{a} b \u{20AC} \u{FFFD} \u{9E58} trailing"
        );
        assert_eq!(rtf_full["warnings"], json!([]));
        let rtf_res = extract_rtf_bytes(rtf, 12);
        assert_eq!(rtf_res["text"].as_str().unwrap().chars().count(), 12);
        assert_eq!(
            rtf_res["warnings"][0],
            "Text was truncated to 12 characters"
        );

        // BOM multi-encoding decoding (UTF-16LE, UTF-32BE, Latin-1 fallback warning)
        let utf16le = [0xFFu8, 0xFE, b'A', 0x00, b'B', 0x00];
        let (dec16, w16) = decode_plaintext_bytes(&utf16le, 100);
        assert_eq!(dec16, "AB");
        assert!(w16.is_empty());

        let utf32be = [0x00u8, 0x00, 0xFE, 0xFF, 0x00, 0x00, 0x00, b'Z'];
        let (dec32, w32) = decode_plaintext_bytes(&utf32be, 100);
        assert_eq!(dec32, "Z");
        assert!(w32.is_empty());

        let invalid_utf8_gbk = [0x80u8, 0xFF, 0xFE];
        let (_, w_latin) = decode_plaintext_bytes(&invalid_utf8_gbk, 100);
        assert!(w_latin.iter().any(|w| w.contains("decoded as latin-1")));

        // CSV with RFC-4180 quotes, embedded newline, and blank-line multi-block split
        let csv = "Col1,Col2\n\"a,b\",\"c\"\"d\"\n\nK,V\n1,2\n";
        let csv_res = delimited_text_bytes(csv.as_bytes(), ".csv", 10_000);
        let csv_text = csv_res["text"].as_str().unwrap();
        assert!(csv_text.contains("## Table block 1"));
        assert!(csv_text.contains("## Table block 2"));
        assert!(csv_text.contains("a,b"));
        assert!(csv_text.contains("c\"d"));

        // Uninferrable delimiter produces explicit warning
        let single_col = delimited_text_bytes(b"onlyonecolumn\nanotherline\n", ".tsv", 10_000);
        assert!(single_col["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w.as_str().unwrap().contains("parsed as tab")));

        // HTML entities, comments, hidden tags, and quoted '>' in attributes
        let html = r#"<!-- comment --><div data-x="a>b"><style>.x{color:red}</style><p>A &amp; B &#65; &#x42; &unknown;</p></div>"#;
        assert_eq!(html_fallback_text(html), "A & B A B &unknown;");

        // PDF scanned detector ignores [error] markers and scales threshold by page count
        let scanned =
            op_pdf_is_scanned(&json!({"text": "[OCR error: timeout] short", "pages": 3})).unwrap();
        assert_eq!(scanned["is_scanned"], true);
        assert_eq!(scanned["visible_len"], 5);
        let digital = op_pdf_is_scanned(&json!({"text": "a".repeat(200), "pages": 3})).unwrap();
        assert_eq!(digital["is_scanned"], false);

        // Finalize doc parser: pre_assets failure vs .pptx empty allowed -> post_assets pptx-visual-local
        let pre_err = op_finalize_doc_parser(&json!({
            "kind": ".docx",
            "text": "   ",
            "method": "text",
            "warnings": ["corrupt stream"],
            "stage": "pre_assets"
        }))
        .unwrap_err();
        assert_eq!(pre_err.message, "corrupt stream");

        let pre_pptx = op_finalize_doc_parser(&json!({
            "kind": ".pptx",
            "text": "",
            "method": "pptx",
            "stage": "pre_assets"
        }))
        .unwrap();
        assert_eq!(pre_pptx["extract_assets"], true);

        let post_visual = op_finalize_doc_parser(&json!({
            "kind": ".pptx",
            "text": "",
            "method": "pptx",
            "stage": "post_assets",
            "has_assets": true,
            "total_pages": 4,
            "visual_warnings": ["slide 2 low res"]
        }))
        .unwrap();
        assert_eq!(post_visual["method"], "pptx-visual-local");
        assert_eq!(post_visual["pages"], 4);
        assert_eq!(post_visual["warnings"], json!(["slide 2 low res"]));

        let post_empty = op_finalize_doc_parser(&json!({
            "kind": ".pptx",
            "text": "",
            "method": "pptx",
            "stage": "post_assets",
            "has_assets": false
        }))
        .unwrap_err();
        assert_eq!(
            post_empty.message,
            "No searchable text or visuals could be extracted"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_op_delimited_text_and_op_extract_rtf_read_bounded_with_limit() {
        use std::io::Write;
        use std::process::Command;
        use std::sync::mpsc;
        use std::time::Duration;

        struct DirGuard(std::path::PathBuf);
        impl Drop for DirGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let dir = DirGuard(
            std::env::temp_dir().join(format!("tofu-ingest-bounded-{}", uuid::Uuid::new_v4())),
        );
        std::fs::create_dir_all(&dir.0).unwrap();

        let write_large = |name: &str, prefix: &[u8], fill_byte: u8, total_fill: usize| {
            let path = dir.0.join(name);
            let mut f = std::fs::File::create(&path).unwrap();
            f.write_all(prefix).unwrap();
            let chunk = vec![fill_byte; 4096];
            let mut left = total_fill;
            while left > 0 {
                let n = left.min(chunk.len());
                f.write_all(&chunk[..n]).unwrap();
                left -= n;
            }
            path
        };

        let total_fill = 4 * 1024 * 1024usize;

        // 1. Regular-file reads truncate cleanly with limit (byte-read bounds are
        //    asserted via CountingReader in test_bounded_delimited_and_rtf_reader_edge_cases).
        let csv_path = write_large("sample.csv", b"a,b\n1,2\n3,4\n", b'x', total_fill);
        let csv_res = op_delimited_text(&json!({
            "path": csv_path.to_str().unwrap(),
            "kind": ".csv",
            "limit": 20
        }))
        .unwrap();
        assert!(csv_res["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w.as_str().unwrap_or("").contains("Text truncated")));

        let rtf_path = write_large(
            "sample.rtf",
            br"{\rtf1{\fonttbl{Arial}}Hello world ",
            b'a',
            total_fill,
        );
        let rtf_res = op_extract_rtf(&json!({
            "path": rtf_path.to_str().unwrap(),
            "limit": 11
        }))
        .unwrap();
        assert_eq!(rtf_res["text"], "Hello world");
        assert_eq!(
            rtf_res["warnings"],
            json!(["Text was truncated to 11 characters"])
        );

        // 2. Writerless FIFO paths must be rejected promptly without blocking.
        let fifo = dir.0.join("stream");
        let status = Command::new("mkfifo").arg(&fifo).status().unwrap();
        assert!(status.success(), "mkfifo failed");

        let assert_rejects_fifo =
            |label: &str, f: fn(&Value) -> StudioResult<Value>, body: Value| {
                let (tx, rx) = mpsc::channel();
                let handle = std::thread::spawn(move || {
                    let _ = tx.send(f(&body));
                });
                let err = rx
                    .recv_timeout(Duration::from_secs(2))
                    .unwrap_or_else(|_| panic!("{label} blocked opening writerless FIFO"))
                    .expect_err("FIFO payload path must be rejected");
                let _ = handle.join();
                assert_eq!(err.error_type, "OSError", "{label}");
                assert!(
                    err.message.contains("not a regular file"),
                    "{label}: {}",
                    err.message
                );
            };

        assert_rejects_fifo(
            "op_delimited_text",
            op_delimited_text,
            json!({"path": fifo.to_str().unwrap(), "kind": ".csv", "limit": 20}),
        );
        assert_rejects_fifo(
            "op_extract_rtf",
            op_extract_rtf,
            json!({"path": fifo.to_str().unwrap(), "limit": 11}),
        );
    }

    #[test]
    fn test_bounded_delimited_and_rtf_reader_edge_cases() {
        struct CountingReader {
            data: Vec<u8>,
            pos: usize,
            max_chunk: usize,
            bytes_read: usize,
        }
        impl Read for CountingReader {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if self.pos >= self.data.len() {
                    return Ok(0);
                }
                let n = buf
                    .len()
                    .min(self.max_chunk)
                    .min(self.data.len() - self.pos);
                buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
                self.pos += n;
                self.bytes_read += n;
                Ok(n)
            }
        }

        // Delimited text: exact byte cap + UTF-8 multi-byte boundary split must NOT fall back to Latin-1.
        // 2 ASCII bytes + 40 3-byte CJK chars = 122 bytes; limit=10 -> cap=52 -> 2 + 16*3 + 2 split bytes.
        let mut utf8_csv = b"a,".to_vec();
        for _ in 0..40 {
            utf8_csv.extend_from_slice("七".as_bytes());
        }
        let mut r = CountingReader {
            data: utf8_csv,
            pos: 0,
            max_chunk: 4096,
            bytes_read: 0,
        };
        let raw = read_bounded_delimited(&mut r, 10).unwrap();
        assert_eq!(r.bytes_read, 53); // 4 + 4*(10+2) + 1 probe byte
        let (decoded, warnings) = decode_plaintext_bytes(&raw, 10);
        assert_eq!(decoded, format!("a,{}", "七".repeat(8)));
        assert!(
            !warnings.iter().any(|w| w.contains("latin-1")),
            "{warnings:?}"
        );
        assert!(warnings.iter().any(|w| w.contains("Text truncated")));

        // UTF-16LE surrogate pair split at cap boundary stays valid UTF-16LE.
        let mut utf16 = vec![0xFFu8, 0xFE, b'A', 0x00, b',', 0x00];
        for _ in 0..40 {
            utf16.extend_from_slice(&[0x3D, 0xD8, 0x00, 0xDE]); // U+1F600
        }
        let mut r16 = CountingReader {
            data: utf16,
            pos: 0,
            max_chunk: 4096,
            bytes_read: 0,
        };
        let raw16 = read_bounded_delimited(&mut r16, 10).unwrap();
        assert_eq!(r16.bytes_read, 53);
        let (dec16, w16) = decode_plaintext_bytes(&raw16, 10);
        assert_eq!(dec16, format!("A,{}", "😀".repeat(8)));
        assert!(!w16.iter().any(|w| w.contains("latin-1")), "{w16:?}");

        // RTF streaming matches slice extraction even with 1-byte chunks and trailing whitespace/newlines.
        let rtf = br"{\rtf1  \par\par\par {\fonttbl{Arial}}a\par\par\par\par b   \u19971?  }";
        let expected_full = extract_rtf_bytes(rtf, 100);
        let mut rr = CountingReader {
            data: rtf.to_vec(),
            pos: 0,
            max_chunk: 1,
            bytes_read: 0,
        };
        assert_eq!(extract_rtf_reader(&mut rr, 100).unwrap(), expected_full);
        assert_eq!(expected_full["text"], "a\n\nb   七");
        assert_eq!(expected_full["warnings"], json!([]));

        // RTF trailing whitespace alone must not trigger truncation warning.
        let rtf_ws = br"{\rtf1 Hello          \par\par\par}";
        let mut rws = CountingReader {
            data: rtf_ws.to_vec(),
            pos: 0,
            max_chunk: 3,
            bytes_read: 0,
        };
        let ws_res = extract_rtf_reader(&mut rws, 5).unwrap();
        assert_eq!(ws_res["text"], "Hello");
        assert_eq!(ws_res["warnings"], json!([]));

        // RTF limit=0: whitespace-only is not truncated, non-ws is truncated.
        assert_eq!(extract_rtf_bytes(br"{\rtf1   }", 0)["warnings"], json!([]));
        assert_eq!(
            extract_rtf_bytes(br"{\rtf1  x}", 0)["warnings"],
            json!(["Text was truncated to 0 characters"])
        );

        // RTF reader stops after first chunk when limit is exceeded on a large stream.
        let mut big_rtf = br"{\rtf1 Hello world ".to_vec();
        big_rtf.resize(128 * 1024, b'z');
        let mut rbig = CountingReader {
            data: big_rtf,
            pos: 0,
            max_chunk: 4096,
            bytes_read: 0,
        };
        let big_res = extract_rtf_reader(&mut rbig, 5).unwrap();
        assert_eq!(rbig.bytes_read, 4096);
        assert_eq!(big_res["text"], "Hello");
        assert_eq!(
            big_res["warnings"],
            json!(["Text was truncated to 5 characters"])
        );
    }
}
